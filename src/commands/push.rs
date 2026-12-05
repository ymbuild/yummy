//! `ymc push` — hot-reload workspace modules into a running remote JVM (ADR-029).
//!
//! The remote JVM carries a hot-reload agent that watches an `inbox/` directory in a volume and
//! speaks a one-line TCP protocol inside the container network (`reload` | `revert` | `status` |
//! `install-hook <class>` | `ping`, one JSON line back). This command builds the named modules,
//! rsyncs their `out/classes` (and `src/main/resources/graphql`) into the inbox over ssh and asks
//! the agent to reload. Three guards keep a push honest: the commit the JVM was built from must be
//! an ancestor of the local HEAD, the version the JVM runs must equal the workspace version, and
//! after the reload every class that changed on the JVM must have a locally modified source.
//!
//! Connection details come from `ym.json` (`push.<name>`), where endpoints may be `${env.VAR}`;
//! a password is taken from `SSHPASS` through `sshpass -e` and never from the repository.
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{anyhow, bail, Context, Result};
use console::style;

use crate::config;
use crate::config::schema::{PushTarget, YmConfig};
use crate::workspace::graph::WorkspaceGraph;

pub struct PushArgs {
    pub modules: Vec<String>,
    pub target: Option<String>,
    pub changed: bool,
    pub no_build: bool,
    pub resources_only: bool,
    pub force: bool,
    pub dry_run: bool,
    pub status: bool,
    pub revert: bool,
    pub install_hook: Option<String>,
}

pub fn execute(args: PushArgs) -> Result<()> {
    let (config_path, cfg) = config::load_or_find_config()?;
    let project = config::project_dir(&config_path);
    let root = config::find_workspace_root(&project).unwrap_or_else(|| project.clone());
    let root_cfg = if root == project { cfg } else { config::load_config(&root.join(config::CONFIG_FILE))? };
    let target = select_target(&root_cfg, args.target.as_deref())?;
    let remote = Remote::connect(&target)?;

    if args.status {
        return print_json(&remote.agent("status")?);
    }
    if args.revert {
        return print_json(&remote.agent("revert")?);
    }
    if let Some(hook_class) = &args.install_hook {
        return print_json(&remote.agent(&format!("install-hook {}", hook_class))?);
    }

    let ws = WorkspaceGraph::build(&root)?;
    let server_commit = remote.exec(&format!(
        "docker exec {} printenv {}",
        shell_quote(&target.container),
        shell_quote(&target.commit_env)
    ))?;
    let server_commit = server_commit.trim().to_string();
    let server_commit_known = !server_commit.is_empty() && git_ok(&root, &["cat-file", "-e", &format!("{}^{{commit}}", server_commit)]);
    let base_ref = if server_commit_known { Some(server_commit.clone()) } else { upstream_ref(&root) };
    let modified = modified_files(&root, base_ref.as_deref())?;
    let differing = changed_modules(&ws, &root, &modified);

    let selected: Vec<String> = if args.changed {
        if differing.is_empty() {
            println!("no module differs from the remote JVM in {}", root.display());
            return Ok(());
        }
        differing.clone()
    } else {
        if args.modules.is_empty() {
            bail!("no module given; name modules to push or use --changed");
        }
        for name in &args.modules {
            if ws.get_package(name).is_none() {
                bail!("module '{}' not found in workspace {}", name, root.display());
            }
        }
        args.modules.clone()
    };
    for name in &selected {
        println!("push: {}  (workspace {})", ws.get_package(name).unwrap().path.display(), root_cfg.name);
    }

    // Guard 1: the JVM must run an ancestor of this HEAD, otherwise pushed classes may reference
    // code the JVM does not have. A commit unknown to this repository (pushing from a sibling
    // workspace whose jars the application bundles) leaves only the version guard.
    if server_commit_known {
        if !git_ok(&root, &["merge-base", "--is-ancestor", &server_commit, "HEAD"]) {
            let head = git_output(&root, &["rev-parse", "--short", "HEAD"]).unwrap_or_default();
            eprintln!(
                "{} remote JVM runs {}, which is not an ancestor of local HEAD {}",
                style(format!("{:>12}", "error")).red().bold(),
                &server_commit[..server_commit.len().min(7)],
                head.trim()
            );
            if !args.force {
                bail!("re-run with --force to push anyway");
            }
        }
    } else if !server_commit.is_empty() {
        println!(
            "{} remote commit {} is not in this repository; relying on the version guard",
            style(format!("{:>12}", "note")).dim(),
            &server_commit[..server_commit.len().min(7)]
        );
    }

    // Guard 2: the version the JVM runs (Implementation-Version of its jar, reported by the agent)
    // must equal this workspace's version — classes built here must match the jars over there.
    let ping = remote.agent("ping")?;
    match (ping.get("version").and_then(|v| v.as_str()), root_cfg.version.as_deref()) {
        (Some(remote_version), Some(local_version)) if remote_version != local_version => {
            eprintln!(
                "{} remote JVM runs version {} but this workspace is {}; classes built here may not match",
                style(format!("{:>12}", "error")).red().bold(),
                remote_version,
                local_version
            );
            if !args.force {
                bail!("re-run with --force to push anyway");
            }
        }
        (None, _) => eprintln!(
            "{} the agent did not report a version; the version guard is skipped",
            style(format!("{:>12}", "warning")).yellow().bold()
        ),
        _ => {}
    }

    for name in &differing {
        if !selected.contains(name) {
            println!(
                "{} {} differs from the remote JVM but is not in this push",
                style(format!("{:>12}", "note")).dim(),
                name
            );
        }
    }

    if args.dry_run {
        println!("dry run: nothing built or pushed");
        return Ok(());
    }

    if !args.no_build && !args.resources_only {
        // A targeted build never writes ym-lock.json (ADR-028), so nothing has to be restored.
        super::build::execute(selected.clone(), false)?;
    }

    let inbox = format!("{}/inbox/", target.volume.trim_end_matches('/'));
    for name in &selected {
        let pkg = ws.get_package(name).unwrap();
        if !args.resources_only {
            let classes = config::output_classes_dir(&pkg.path);
            if !classes.is_dir() {
                bail!("{} missing; build first or drop --no-build", classes.display());
            }
            remote.rsync(&classes, &inbox, Some("*.graphqls"))?;
        }
        let graphql = pkg.path.join("src").join("main").join("resources").join("graphql");
        if graphql.is_dir() {
            remote.rsync(&graphql, &format!("{}graphql/", inbox), None)?;
        }
    }

    let result = remote.agent("reload")?;
    print_json(&result)?;

    // Guard 3: a class that differs on the JVM although its source is untouched here means this
    // checkout does not match the jars the JVM runs (stale checkout, or the same version was
    // republished); pushing it would roll back someone else's code.
    let module_dirs: Vec<PathBuf> = selected.iter().map(|name| ws.get_package(name).unwrap().path.clone()).collect();
    let unexpected = unexpected_changes(&result, &module_dirs, &modified);
    if !unexpected.is_empty() {
        eprintln!(
            "{} these classes differ from the remote JVM but their sources are unmodified here; the workspace may not match the jars it runs:",
            style(format!("{:>12}", "warning")).yellow().bold()
        );
        for (class_name, source) in unexpected {
            eprintln!("  {}  <- {}", class_name, source.strip_prefix(&root).unwrap_or(&source).display());
        }
    }
    Ok(())
}

fn select_target(root_cfg: &YmConfig, name: Option<&str>) -> Result<PushTarget> {
    let targets = root_cfg
        .push
        .as_ref()
        .filter(|targets| !targets.is_empty())
        .ok_or_else(|| anyhow!("ym.json has no `push` targets; add `\"push\": {{ \"dev\": {{ ... }} }}` at the workspace root"))?;
    let target = match name {
        Some(name) => targets.get(name).ok_or_else(|| {
            anyhow!("push target '{}' not found; configured: {}", name, targets.keys().cloned().collect::<Vec<_>>().join(", "))
        })?,
        None if targets.len() == 1 => targets.values().next().unwrap(),
        None => bail!(
            "several push targets are configured ({}); pick one with --target",
            targets.keys().cloned().collect::<Vec<_>>().join(", ")
        ),
    };
    Ok(PushTarget {
        ssh: YmConfig::resolve_env_vars(&target.ssh),
        port: target.port.as_deref().map(YmConfig::resolve_env_vars).filter(|port| !port.is_empty()),
        ..target.clone()
    })
}

/// An ssh session to the host that runs the JVM. Password authentication goes through
/// `sshpass -e` when `SSHPASS` is set; when the host is not reachable directly the CONNECT tunnel
/// of `http_proxy` is used. rsync gets the same command through a generated wrapper script, which
/// keeps the `ProxyCommand` quoting intact.
struct Remote {
    program: String,
    ssh_args: Vec<String>,
    destination: String,
    wrapper: tempfile::TempPath,
    target: PushTarget,
}

impl Remote {
    fn connect(target: &PushTarget) -> Result<Remote> {
        if target.ssh.is_empty() {
            bail!("push target has an empty `ssh` endpoint (is the referenced environment variable set?)");
        }
        let (program, mut ssh_args) = if std::env::var_os("SSHPASS").is_some() {
            ("sshpass".to_string(), vec!["-e".to_string(), "ssh".to_string()])
        } else {
            ("ssh".to_string(), Vec::new())
        };
        ssh_args.extend(["-o", "StrictHostKeyChecking=no", "-o", "ConnectTimeout=10", "-o", "LogLevel=ERROR"].map(String::from));
        if let Some(port) = &target.port {
            ssh_args.extend(["-p".to_string(), port.clone()]);
        }
        let destination = target.ssh.clone();

        let direct = Command::new(&program)
            .args(&ssh_args)
            .arg(&destination)
            .arg("true")
            .output()
            .with_context(|| format!("cannot run {}", program))?;
        if !direct.status.success() {
            let proxy = std::env::var("http_proxy")
                .ok()
                .map(|proxy| proxy.trim_start_matches("http://").trim_end_matches('/').to_string())
                .filter(|proxy| !proxy.is_empty())
                .ok_or_else(|| anyhow!("cannot reach {} directly and http_proxy is unset", destination))?;
            ssh_args.extend(["-o".to_string(), format!("ProxyCommand=nc -X connect -x {} %h %p", proxy)]);
            let tunneled = Command::new(&program).args(&ssh_args).arg(&destination).arg("true").output()?;
            if !tunneled.status.success() {
                bail!("cannot reach {} directly nor through {}: {}", destination, proxy, String::from_utf8_lossy(&tunneled.stderr).trim());
            }
        }

        let mut wrapper = tempfile::Builder::new().prefix("ym-push-ssh-").tempfile()?;
        writeln!(wrapper, "#!/usr/bin/env bash")?;
        let quoted: Vec<String> = std::iter::once(program.clone()).chain(ssh_args.iter().cloned()).map(|part| shell_quote(&part)).collect();
        writeln!(wrapper, "exec {} \"$@\"", quoted.join(" "))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(wrapper.path(), std::fs::Permissions::from_mode(0o700))?;
        }
        // Keep only the path: a script that is still open for writing cannot be executed
        // (ETXTBSY), and rsync reports that as an IPC error.
        let wrapper = wrapper.into_temp_path();
        Ok(Remote { program, ssh_args, destination, wrapper, target: target.clone() })
    }

    fn exec(&self, remote_command: &str) -> Result<String> {
        let output = Command::new(&self.program)
            .args(&self.ssh_args)
            .arg(&self.destination)
            .arg(remote_command)
            .output()
            .with_context(|| format!("cannot run {}", self.program))?;
        if !output.status.success() {
            bail!("remote command failed on {}: {}\n  {}", self.destination, remote_command, String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    fn rsync(&self, local_dir: &Path, remote_dir: &str, exclude: Option<&str>) -> Result<()> {
        let mut command = Command::new("rsync");
        command.arg("-rlpt").arg("-e").arg(&*self.wrapper);
        if let Some(pattern) = exclude {
            command.arg(format!("--exclude={}", pattern));
        }
        let mut source = local_dir.as_os_str().to_owned();
        source.push("/");
        command.arg(source).arg(format!("{}:{}", self.destination, remote_dir));
        let status = command.status().context("cannot run rsync")?;
        if !status.success() {
            bail!("rsync of {} to {} failed", local_dir.display(), remote_dir);
        }
        Ok(())
    }

    /// One request line to the agent inside the container, answered with one JSON line.
    fn agent(&self, line: &str) -> Result<serde_json::Value> {
        // The template travels inside single quotes to the remote shell, so its double quotes stay
        // literal; a network name holding a quote would break the template and is dropped.
        let inspect = match &self.target.network {
            Some(network) => format!("{{{{(index .NetworkSettings.Networks \"{}\").IPAddress}}}}", network.replace('"', "")),
            None => "{{range .NetworkSettings.Networks}}{{.IPAddress}} {{end}}".to_string(),
        };
        let ip = self.exec(&format!("docker inspect -f '{}' {}", inspect, shell_quote(&self.target.container)))?;
        let ip = ip.split_whitespace().next().map(str::to_string).ok_or_else(|| anyhow!("container {} has no network address", self.target.container))?;
        let response = self.exec(&format!(
            "printf '%s\\n' {} | nc -w 180 {} {}",
            shell_quote(line),
            ip,
            self.target.agent_port
        ))?;
        let response = response.trim();
        if response.is_empty() {
            bail!("the agent on {}:{} did not answer `{}`", ip, self.target.agent_port, line);
        }
        serde_json::from_str(response).with_context(|| format!("agent answered `{}` with something other than JSON: {}", line, response))
    }
}

fn print_json(value: &serde_json::Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

/// Single-quote for a POSIX shell (the remote side runs through the login shell).
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn git_ok(repo: &Path, args: &[&str]) -> bool {
    Command::new("git").arg("-C").arg(repo).args(args).output().map(|output| output.status.success()).unwrap_or(false)
}

fn git_output(repo: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git").arg("-C").arg(repo).args(args).output().ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).to_string())
}

fn upstream_ref(repo: &Path) -> Option<String> {
    git_output(repo, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{upstream}"]).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Absolute paths of files that differ from `base`: working-tree changes (including untracked
/// files) plus everything committed after `base`.
fn modified_files(repo: &Path, base: Option<&str>) -> Result<HashSet<PathBuf>> {
    let mut files: HashSet<PathBuf> = HashSet::new();
    let status = git_output(repo, &["status", "--porcelain", "--untracked-files=all"]).unwrap_or_default();
    for line in status.lines() {
        // `XY path` or `XY old -> new`: the last token is the path that exists now.
        if let Some(path) = line.get(3..).and_then(|rest| rest.rsplit(" -> ").next()) {
            files.insert(repo.join(path.trim()));
        }
    }
    if let Some(base) = base {
        let range = format!("{}..HEAD", base);
        for path in git_output(repo, &["diff", "--name-only", &range]).unwrap_or_default().lines() {
            if !path.trim().is_empty() {
                files.insert(repo.join(path.trim()));
            }
        }
    }
    Ok(files)
}

/// Modules whose `src/` holds one of `modified`, in workspace order.
fn changed_modules(ws: &WorkspaceGraph, root: &Path, modified: &HashSet<PathBuf>) -> Vec<String> {
    let mut by_path: Vec<(PathBuf, String)> = ws
        .all_packages()
        .into_iter()
        .filter_map(|name| ws.get_package(&name).map(|pkg| (pkg.path.join("src"), name)))
        .collect();
    by_path.sort();
    let mut changed: Vec<String> = Vec::new();
    for (src_dir, name) in by_path {
        if modified.iter().any(|file| file.starts_with(&src_dir)) && !changed.contains(&name) {
            changed.push(name);
        }
    }
    let _ = root;
    changed
}

/// Classes the agent reports as changed or added whose source lives in one of `module_dirs` but is
/// not among the locally modified files.
fn unexpected_changes(result: &serde_json::Value, module_dirs: &[PathBuf], modified: &HashSet<PathBuf>) -> Vec<(String, PathBuf)> {
    let mut names: Vec<String> = Vec::new();
    for change in result.get("changed").and_then(|v| v.as_array()).into_iter().flatten() {
        if change.get("kind").and_then(|k| k.as_str()) == Some("UNCHANGED") {
            continue;
        }
        if let Some(name) = change.get("name").and_then(|n| n.as_str()) {
            names.push(name.to_string());
        }
    }
    for added in result.get("added").and_then(|v| v.as_array()).into_iter().flatten() {
        if let Some(name) = added.as_str() {
            names.push(name.to_string());
        }
    }
    let mut unexpected: Vec<(String, PathBuf)> = Vec::new();
    let mut seen: HashMap<String, ()> = HashMap::new();
    for name in names {
        let outer = name.split('$').next().unwrap_or(&name);
        let relative = format!("{}.java", outer.replace('.', "/"));
        if seen.insert(relative.clone(), ()).is_some() {
            continue;
        }
        let source = module_dirs
            .iter()
            .map(|dir| config::source_dir(dir).join(&relative))
            .find(|candidate| candidate.exists());
        if let Some(source) = source {
            if !modified.contains(&source) {
                unexpected.push((name, source));
            }
        }
    }
    unexpected
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_target_resolves_env_references_and_defaults_to_the_single_target() {
        let _guard = crate::test_support::HomeGuard::redirect(std::env::temp_dir().as_path());
        unsafe { std::env::set_var("YM_PUSH_TEST_SSH", "dev@example.invalid") };
        let cfg: YmConfig = serde_json::from_str(
            r#"{"name":"root","groupId":"g","version":"1.2.3",
                "push":{"dev":{"ssh":"${env.YM_PUSH_TEST_SSH}","port":"${env.YM_PUSH_TEST_PORT_UNSET}",
                                "container":"app","volume":"/var/lib/docker/volumes/temp_data/_data/hot"}}}"#,
        )
        .unwrap();
        let target = select_target(&cfg, None).unwrap();
        assert_eq!(target.ssh, "dev@example.invalid");
        assert_eq!(target.port, None, "an unset environment variable means no explicit port");
        assert_eq!(target.agent_port, 9876);
        assert_eq!(target.commit_env, "GIT_COMMIT");
        assert!(select_target(&cfg, Some("prod")).is_err());
        unsafe { std::env::remove_var("YM_PUSH_TEST_SSH") };
    }

    #[test]
    fn unexpected_changes_names_classes_whose_sources_are_untouched() {
        let module = tempfile::tempdir().unwrap();
        let sources = module.path().join("src").join("main").join("java").join("com").join("example");
        std::fs::create_dir_all(&sources).unwrap();
        std::fs::write(sources.join("Touched.java"), "class Touched {}").unwrap();
        std::fs::write(sources.join("Untouched.java"), "class Untouched {}").unwrap();
        let result: serde_json::Value = serde_json::json!({
            "changed": [
                {"name": "com.example.Touched", "kind": "BODY"},
                {"name": "com.example.Untouched$Inner", "kind": "BODY"},
                {"name": "com.example.Same", "kind": "UNCHANGED"}
            ],
            "added": ["com.example.NewController", "com.example.Untouched"]
        });
        let modified: HashSet<PathBuf> = HashSet::from([sources.join("Touched.java")]);
        let unexpected = unexpected_changes(&result, &[module.path().to_path_buf()], &modified);
        let names: Vec<&str> = unexpected.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, vec!["com.example.Untouched$Inner"], "one warning per source file, untouched only");
    }

    #[test]
    fn shell_quote_survives_single_quotes() {
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
        assert_eq!(shell_quote("reload"), "'reload'");
    }
}
