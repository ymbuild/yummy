//! One arbitration per workspace (ADR-028).
//!
//! `ym-lock.json` records the result of resolving every module's Maven declarations together:
//! one version, one scope and the winner-normalized edges per artifact, under the BOM constraints
//! of the yummy plugins the workspace declares. Everything that needs jars is a projection of
//! that graph — the compile classpath of a module (`distribute_jars_per_module`) and the runtime
//! closure a fat jar packages (`runtime_closure_jars`) — so compiling and packaging cannot
//! disagree about a version. The lockfile is only written by declarative commands (`ym install`,
//! `ymc build` without a target); a build of some targets resolves in memory and reports a stale
//! lock instead of rewriting it with a truncated closure.
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use anyhow::{anyhow, bail, Result};

use crate::config;
use crate::config::schema::{is_maven_dep, Lockfile, YmConfig};
use crate::workspace::graph::WorkspaceGraph;
use crate::workspace::resolver::{self, MavenCoord, RegistryEntry};

pub struct WorkspaceResolution {
    /// The arbitration result; complete for every module in `packages` and pruned to what their
    /// declarations reach.
    pub lock: Lockfile,
    /// Compile classpath jars per module (all scopes), walked from the lock.
    pub per_module_jars: HashMap<String, Vec<PathBuf>>,
    /// True when the lockfile on disk did not answer this resolution: its `config_hash` did not
    /// match the root `ym.json`, or the graph came out different from what was on disk. A
    /// declarative command persists the result; an executive one tells the user to run
    /// `ym install`.
    pub stale: bool,
}

/// Resolve the Maven dependencies of `packages` as one graph. `closure_cache` maps every package
/// to its transitive workspace closure; a module's seeds include the declarations of the workspace
/// modules it depends on, so its compile classpath covers what those modules expose.
pub fn resolve_workspace(
    root: &Path,
    root_cfg: &YmConfig,
    ws: &WorkspaceGraph,
    packages: &[String],
    closure_cache: &HashMap<String, Vec<String>>,
) -> Result<WorkspaceResolution> {
    for name in packages {
        let pkg = ws.get_package(name).ok_or_else(|| anyhow!("module '{}' not found in workspace", name))?;
        let errors = pkg.config.validate_workspace_deps(root_cfg);
        if !errors.is_empty() {
            for error in &errors {
                eprintln!(
                    "{} {}: {}",
                    console::style(format!("{:>12}", "error")).red().bold(),
                    name,
                    error
                );
            }
            bail!("Invalid workspace dependency declarations in '{}'", name);
        }
    }

    let root_resolutions = root_cfg.resolved_resolutions(root_cfg);
    let own_module_deps: HashMap<String, BTreeMap<String, String>> = packages
        .iter()
        .map(|name| {
            let pkg = ws.get_package(name).unwrap();
            let mut deps = pkg.config.maven_dependencies_with_root(root_cfg);
            for (coord, version) in &root_resolutions {
                if deps.contains_key(coord) {
                    deps.insert(coord.clone(), version.clone());
                }
            }
            (name.clone(), deps)
        })
        .collect();
    let all_module_deps: Vec<(String, BTreeMap<String, String>)> = packages
        .iter()
        .map(|name| {
            let mut deps = own_module_deps.get(name).cloned().unwrap_or_default();
            for ws_dep in closure_cache.get(name).into_iter().flatten() {
                if ws_dep == name {
                    continue;
                }
                for (coord, version) in own_module_deps.get(ws_dep).into_iter().flatten() {
                    deps.entry(coord.clone()).or_insert(version.clone());
                }
            }
            (name.clone(), deps)
        })
        .collect();

    let mut dep_scopes: HashMap<String, String> = HashMap::new();
    for name in packages {
        for (artifact, scope) in module_dep_scopes(&ws.get_package(name).unwrap().config, root_cfg) {
            let merged = match dep_scopes.get(&artifact) {
                Some(existing) => resolver::stronger_scope(existing, &scope),
                None => scope,
            };
            dep_scopes.insert(artifact, merged);
        }
    }

    let registries = root_cfg.registry_entries();
    let exclusions = config_exclusions(root_cfg);
    let cache = config::maven_cache_dir();
    let declarations = resolver::merge_module_declarations(&all_module_deps);
    let constraints = plugin_constraints_for(&registries, &plugin_coords(&declarations))?;

    let on_disk = config::load_lockfile(root)?;
    let mut lock = config::load_lockfile_checked(root, root_cfg)?;
    let hash_matched = on_disk.config_hash == lock.config_hash;
    let before = lock.dependencies.clone();
    let per_module_jars = resolver::resolve_workspace_deps(
        &all_module_deps, &cache, &mut lock, &registries, &exclusions, &root_resolutions, &constraints, &dep_scopes,
    )?;
    resolver::retain_reachable(&mut lock, &declarations);
    let stale = !hash_matched || before != lock.dependencies;
    Ok(WorkspaceResolution { lock, per_module_jars, stale })
}

/// The runtime closure of a fat jar: every jar the `compile` + `runtime` declarations of `modules`
/// reach in `lock`, filtered by the scope the lock recorded, plus each module's URL / git / lib
/// dependencies. Walked on the in-memory lock of the current build — the same graph the modules
/// were compiled against.
pub fn runtime_closure_jars(
    root_cfg: &YmConfig,
    ws: &WorkspaceGraph,
    modules: &[String],
    lock: &Lockfile,
    cache: &Path,
) -> Result<Vec<PathBuf>> {
    const RUNTIME_SCOPES: [&str; 2] = ["compile", "runtime"];
    let start = Instant::now();
    let winners = resolver::lock_winners(lock);
    let root_resolutions = root_cfg.resolved_resolutions(root_cfg);
    let root_exclusions = config_exclusions(root_cfg);
    // Modules share most of the graph; look each jar up on disk once.
    let mut jar_on_disk: HashMap<String, Option<PathBuf>> = HashMap::new();
    let mut jars: Vec<PathBuf> = Vec::new();

    for name in modules {
        let pkg = ws.get_package(name).ok_or_else(|| anyhow!("module '{}' not found in workspace", name))?;
        let mut seeds = pkg.config.maven_dependencies_for_scopes_with_root(&RUNTIME_SCOPES, root_cfg);
        for (coord, version) in &root_resolutions {
            if seeds.contains_key(coord) {
                seeds.insert(coord.clone(), version.clone());
            }
        }
        let mut excluded: HashSet<String> = root_exclusions.iter().cloned().collect();
        excluded.extend(config_exclusions(&pkg.config));

        let mut visited: HashSet<String> = HashSet::new();
        let mut queue: VecDeque<MavenCoord> = VecDeque::new();
        for (coord, version) in &seeds {
            queue.push_back(MavenCoord::parse(coord, version)?);
        }
        while let Some(declared) = queue.pop_front() {
            let artifact = format!("{}:{}", declared.group_id, declared.artifact_id);
            if excluded.contains(&artifact) {
                continue;
            }
            let coord = if lock.dependencies.contains_key(&declared.versioned_key()) {
                declared
            } else {
                match winners.get(&resolver::artifact_key(&declared)) {
                    Some(winner) if resolver::version_compare(&winner.version, &declared.version) >= 0 => winner.clone(),
                    _ => bail!(
                        "ym-lock.json has no entry for {} declared by '{}' although the workspace resolution covered it",
                        declared.versioned_key(),
                        name
                    ),
                }
            };
            let key = coord.versioned_key();
            if !visited.insert(key.clone()) {
                continue;
            }
            let entry = &lock.dependencies[&key];
            let in_scope = entry.scope.as_deref().map(|scope| RUNTIME_SCOPES.contains(&scope)).unwrap_or(true);
            if in_scope {
                let jar = jar_on_disk
                    .entry(key.clone())
                    .or_insert_with(|| Some(coord.jar_path(cache)).filter(|jar| jar.exists()));
                if let Some(jar) = jar {
                    jars.push(jar.clone());
                }
            }
            for dep_key in entry.dependencies.iter().flatten() {
                if let Some(mut dep) = MavenCoord::from_versioned_key(dep_key) {
                    if let Some(forced) = root_resolutions.get(&format!("{}:{}", dep.group_id, dep.artifact_id)) {
                        dep.version = forced.clone();
                    }
                    queue.push_back(dep);
                }
            }
        }

        jars.extend(crate::commands::build::resolve_url_deps(&pkg.config, cache)?);
        jars.extend(crate::commands::build::resolve_git_deps(&pkg.config, cache)?);
        jars.extend(crate::commands::build::resolve_lib_dirs(&pkg.path, &pkg.config));
    }
    resolver::append_native_jars(&mut jars);
    if resolver::resolve_trace_enabled() {
        eprintln!(
            "[trace] runtime closure projection modules={} jars={} ms={}",
            modules.len(),
            jars.len(),
            start.elapsed().as_millis()
        );
    }
    Ok(jars)
}

/// Scope of each Maven artifact `cfg` declares, keyed by `groupId:artifactId` resolved through the
/// root's scope mapping. `devDependencies` are `provided`.
fn module_dep_scopes(cfg: &YmConfig, root: &YmConfig) -> HashMap<String, String> {
    let mut scopes: HashMap<String, String> = HashMap::new();
    for (key, value) in cfg.dependencies.iter().flatten() {
        if is_maven_dep(key) {
            scopes.insert(root.resolve_key(key), value.scope().to_string());
        }
    }
    for key in cfg.dev_dependencies.iter().flatten().map(|(key, _)| key) {
        if is_maven_dep(key) {
            let artifact = root.resolve_key(key);
            let merged = match scopes.get(&artifact) {
                Some(existing) => resolver::stronger_scope(existing, "provided"),
                None => "provided".to_string(),
            };
            scopes.insert(artifact, merged);
        }
    }
    scopes
}

fn config_exclusions(cfg: &YmConfig) -> Vec<String> {
    let mut exclusions = cfg.exclusions.clone().unwrap_or_default();
    exclusions.extend(cfg.per_dependency_exclusions());
    exclusions.extend(cfg.resolved_exclusions());
    exclusions
}

/// The yummy plugins among `declarations` (`sh.yummy:yummy-plugin-*`), whose BOMs constrain the
/// resolution.
pub fn plugin_coords(declarations: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    declarations
        .iter()
        .filter(|(coord, _)| coord.starts_with("sh.yummy:") && coord.contains("yummy-plugin"))
        .map(|(coord, version)| (coord.clone(), version.clone()))
        .collect()
}

/// BOM constraints of the plugins `cfg` declares (versions inherited from the workspace root when
/// `project` is a child), for the per-module resolutions of `ymc dev` / `ymc test` / a single
/// module.
pub fn plugin_constraints(project: &Path, cfg: &YmConfig) -> Result<BTreeMap<String, String>> {
    let root_cfg = config::find_workspace_root(project)
        .filter(|root| root != project)
        .and_then(|root| config::load_config(&root.join(config::CONFIG_FILE)).ok());
    let (declarations, mut registries) = match &root_cfg {
        Some(root) => (cfg.maven_dependencies_with_root(root), root.registry_entries()),
        None => (cfg.maven_dependencies(), Vec::new()),
    };
    for entry in cfg.registry_entries() {
        if !registries.iter().any(|existing| existing.url == entry.url) {
            registries.insert(0, entry);
        }
    }
    plugin_constraints_for(&registries, &plugin_coords(&declarations))
}

/// Managed versions from the BOMs the given plugins import. The plugin jars are downloaded first,
/// so a cold cache yields the same constraints as a warm one; the result is memoized per process
/// on (registries, plugin coordinates) because parsing the Spring Boot BOM tree costs tens of
/// milliseconds and a build asks for it per module (ADR-027).
pub fn plugin_constraints_for(
    registries: &[RegistryEntry],
    plugin_coords: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    static MEMO: std::sync::LazyLock<Mutex<HashMap<String, BTreeMap<String, String>>>> =
        std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
    if plugin_coords.is_empty() {
        return Ok(BTreeMap::new());
    }
    let memo_key = format!(
        "{}\n{}",
        registries.iter().map(|entry| entry.url.as_str()).collect::<Vec<_>>().join("\n"),
        plugin_coords.iter().map(|(coord, version)| format!("{}={}", coord, version)).collect::<Vec<_>>().join("\n")
    );
    if let Some(managed) = MEMO.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get(&memo_key) {
        return Ok(managed.clone());
    }

    let cache = config::maven_cache_dir();
    // A plugin jar that is not cached yet is resolved and downloaded like any declaration, so a
    // cold cache yields the same constraints as a warm one; a warm cache skips the resolver.
    let missing: BTreeMap<String, String> = plugin_coords
        .iter()
        .filter(|(coord, version)| {
            MavenCoord::parse(coord, version).map(|plugin| !plugin.jar_path(&cache).exists()).unwrap_or(true)
        })
        .map(|(coord, version)| (coord.clone(), version.clone()))
        .collect();
    if !missing.is_empty() {
        resolver::resolve_and_download_with_scopes(
            &missing, &cache, &mut Lockfile::default(), registries, &[], &BTreeMap::new(), &HashMap::new(),
        )?;
    }
    let managed = managed_versions_from_plugins(plugin_coords, &cache, registries)?;
    MEMO.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(memo_key, managed.clone());
    Ok(managed)
}

/// Read `META-INF/ym-plugins/*.json` from each plugin jar, fetch the BOM it names and collect the
/// managed versions. BOM version: from the metadata GAV if present, otherwise the plugin version
/// (e.g. `yummy-plugin-spring-boot:4.0.3` → `spring-boot-dependencies:4.0.3`).
fn managed_versions_from_plugins(
    plugin_coords: &BTreeMap<String, String>,
    cache_dir: &Path,
    registries: &[RegistryEntry],
) -> Result<BTreeMap<String, String>> {
    static LOGGED_BOMS: std::sync::LazyLock<Mutex<HashSet<String>>> =
        std::sync::LazyLock::new(|| Mutex::new(HashSet::new()));
    let mut managed = BTreeMap::new();

    for (coord, version) in plugin_coords {
        let plugin = MavenCoord::parse(coord, version)?;
        let jar_path = plugin.jar_path(cache_dir);
        let file = match std::fs::File::open(&jar_path) {
            Ok(file) => file,
            Err(_) => continue,
        };
        let mut archive = match zip::ZipArchive::new(std::io::BufReader::new(file)) {
            Ok(archive) => archive,
            Err(_) => continue,
        };

        for index in 0..archive.len() {
            let mut entry = match archive.by_index(index) {
                Ok(entry) => entry,
                Err(_) => continue,
            };
            let name = entry.name().to_string();
            if !name.starts_with("META-INF/ym-plugins/") || !name.ends_with(".json") {
                continue;
            }
            let mut content = String::new();
            use std::io::Read;
            let _ = entry.read_to_string(&mut content);

            let Some(bom_ga) = extract_json_field(&content, "dependencyManagement") else { continue };
            let bom_parts: Vec<&str> = bom_ga.split(':').collect();
            if bom_parts.len() < 2 {
                continue;
            }
            let bom_version = if bom_parts.len() >= 3 { bom_parts[2].to_string() } else { plugin.version.clone() };
            let bom_pom_path = cache_dir
                .join(bom_parts[0])
                .join(bom_parts[1])
                .join(&bom_version)
                .join(format!("{}-{}.pom", bom_parts[1], bom_version));

            if !bom_pom_path.exists() {
                let url = format!(
                    "https://repo1.maven.org/maven2/{}/{}/{}/{}-{}.pom",
                    bom_parts[0].replace('.', "/"),
                    bom_parts[1],
                    bom_version,
                    bom_parts[1],
                    bom_version
                );
                if let Some(parent) = bom_pom_path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if let Ok(client) = client_for_bom() {
                    if let Ok(response) = client.get(&url).send() {
                        if response.status().is_success() {
                            if let Ok(bytes) = response.bytes() {
                                let _ = std::fs::write(&bom_pom_path, &bytes);
                            }
                        }
                    }
                }
            }

            let Ok(pom_content) = std::fs::read_to_string(&bom_pom_path) else { continue };
            let Ok(doc) = roxmltree::Document::parse(&pom_content) else { continue };
            let props = resolver::collect_pom_properties(&doc);
            let Ok(client) = client_for_bom() else { continue };
            let bom_managed = resolver::collect_managed_versions_with_bom(&doc, &props, &client, cache_dir, registries, 0);
            for (artifact, managed_version) in bom_managed {
                managed.entry(artifact).or_insert(managed_version);
            }
            let bom_key = format!("{}:{}", bom_ga, managed.len());
            if LOGGED_BOMS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(bom_key) {
                eprintln!(
                    "{} Applied {} ({} version constraints)",
                    console::style(format!("{:>12}", "BOM")).cyan().bold(),
                    bom_ga,
                    managed.len()
                );
            }
        }
    }

    Ok(managed)
}

fn client_for_bom() -> Result<reqwest::blocking::Client> {
    Ok(reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()?)
}

fn extract_json_field(json: &str, field: &str) -> Option<String> {
    let pattern = format!("\"{}\"", field);
    let index = json.find(&pattern)?;
    let rest = &json[index + pattern.len()..];
    let colon = rest.find(':')?;
    let rest = &rest[colon + 1..];
    let quote_start = rest.find('"')?;
    let rest = &rest[quote_start + 1..];
    let quote_end = rest.find('"')?;
    Some(rest[..quote_end].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::schema::ResolvedDependency;

    #[test]
    fn plugin_coords_selects_the_declared_yummy_plugins_only() {
        let declarations = BTreeMap::from([
            ("sh.yummy:yummy-plugin-spring-boot".to_string(), "4.0.3".to_string()),
            ("sh.yummy:something-else".to_string(), "1.0".to_string()),
            ("org.springframework.boot:spring-boot".to_string(), "4.0.3".to_string()),
        ]);
        let plugins = plugin_coords(&declarations);
        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins.get("sh.yummy:yummy-plugin-spring-boot").map(String::as_str), Some("4.0.3"));
    }

    fn write_workspace(root: &Path) {
        std::fs::write(
            root.join(config::CONFIG_FILE),
            r#"{"name":"root","groupId":"com.example","workspaces":["app","lib"],
                "dependencies":{"@slf4j/slf4j-api":"2.0.17","g:runtime-only":"1.0","g:provided-only":"1.0"},
                "scopeMapping":{"@slf4j/slf4j-api":"org.slf4j:slf4j-api"}}"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(
            root.join("app").join(config::CONFIG_FILE),
            r#"{"name":"app","groupId":"com.example","main":"com.example.App",
                "dependencies":{"@slf4j/slf4j-api":{"workspace":true},"g:runtime-only":{"workspace":true,"scope":"runtime"},"lib":{"workspace":true}},
                "devDependencies":{"g:provided-only":{"workspace":true}}}"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join("lib")).unwrap();
        std::fs::write(
            root.join("lib").join(config::CONFIG_FILE),
            r#"{"name":"lib","groupId":"com.example","dependencies":{"g:lib-dep":"1.0"}}"#,
        )
        .unwrap();
    }

    fn entry(deps: &[&str], scope: &str) -> ResolvedDependency {
        ResolvedDependency {
            sha256: None,
            dependencies: if deps.is_empty() { None } else { Some(deps.iter().map(|d| d.to_string()).collect()) },
            scope: Some(scope.to_string()),
        }
    }

    fn touch_jar(cache: &Path, key: &str) {
        let jar = MavenCoord::from_versioned_key(key).unwrap().jar_path(cache);
        std::fs::create_dir_all(jar.parent().unwrap()).unwrap();
        std::fs::write(jar, b"jar").unwrap();
    }

    #[test]
    fn runtime_closure_follows_lock_winners_and_filters_by_lock_scope() {
        // The app declares slf4j-api 2.0.17; the arbitration recorded 2.0.18 (a transitive
        // requirement won). runtime-only is declared with scope runtime, provided-only as a
        // devDependency; lib-dep is declared by the workspace module `lib` the app depends on.
        let workspace = tempfile::tempdir().unwrap();
        write_workspace(workspace.path());
        let root_cfg = config::load_config(&workspace.path().join(config::CONFIG_FILE)).unwrap();
        let ws = WorkspaceGraph::build(workspace.path()).unwrap();

        let mut lock = Lockfile::default();
        lock.dependencies.insert("org.slf4j:slf4j-api:2.0.18".into(), entry(&["g:transitive:1.0"], "compile"));
        lock.dependencies.insert("g:transitive:1.0".into(), entry(&[], "compile"));
        lock.dependencies.insert("g:runtime-only:1.0".into(), entry(&[], "runtime"));
        lock.dependencies.insert("g:provided-only:1.0".into(), entry(&[], "provided"));
        lock.dependencies.insert("g:lib-dep:1.0".into(), entry(&[], "compile"));
        let cache = tempfile::tempdir().unwrap();
        for key in ["org.slf4j:slf4j-api:2.0.18", "g:transitive:1.0", "g:runtime-only:1.0", "g:provided-only:1.0", "g:lib-dep:1.0"] {
            touch_jar(cache.path(), key);
        }

        let modules = vec!["lib".to_string(), "app".to_string()];
        let jars = runtime_closure_jars(&root_cfg, &ws, &modules, &lock, cache.path()).unwrap();
        let mut names: Vec<String> = jars.iter().map(|j| j.file_name().unwrap().to_string_lossy().to_string()).collect();
        names.sort();
        assert_eq!(
            names,
            vec!["lib-dep-1.0.jar", "runtime-only-1.0.jar", "slf4j-api-2.0.18.jar", "transitive-1.0.jar"],
            "winner followed, runtime kept, provided dropped"
        );
    }

    #[test]
    fn runtime_closure_fails_loud_on_a_declaration_the_lock_does_not_cover() {
        let workspace = tempfile::tempdir().unwrap();
        write_workspace(workspace.path());
        let root_cfg = config::load_config(&workspace.path().join(config::CONFIG_FILE)).unwrap();
        let ws = WorkspaceGraph::build(workspace.path()).unwrap();
        let lock = Lockfile::default();
        let cache = tempfile::tempdir().unwrap();
        let error = runtime_closure_jars(&root_cfg, &ws, &["lib".to_string()], &lock, cache.path())
            .err()
            .expect("an uncovered declaration must not be skipped silently");
        assert!(error.to_string().contains("g:lib-dep:1.0"), "{}", error);
    }

    #[test]
    fn module_dep_scopes_resolves_keys_through_the_root_and_marks_dev_dependencies_provided() {
        let workspace = tempfile::tempdir().unwrap();
        write_workspace(workspace.path());
        let root_cfg = config::load_config(&workspace.path().join(config::CONFIG_FILE)).unwrap();
        let app_cfg = config::load_config(&workspace.path().join("app").join(config::CONFIG_FILE)).unwrap();
        let scopes = module_dep_scopes(&app_cfg, &root_cfg);
        assert_eq!(scopes.get("org.slf4j:slf4j-api").map(String::as_str), Some("compile"));
        assert_eq!(scopes.get("g:runtime-only").map(String::as_str), Some("runtime"));
        assert_eq!(scopes.get("g:provided-only").map(String::as_str), Some("provided"));
        assert!(!scopes.contains_key("lib"), "workspace module references are not Maven artifacts");
    }
}
