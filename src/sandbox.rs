//! Runs shell commands in throwaway docker containers: no network, the target read-only, and only /tmp kept, until the
//! session ends.

use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::time::timeout;

use crate::bounded::Bounded;
use crate::engagement::Exec;
use crate::message::Call;

pub struct Sandbox {
    docker: Docker,
    /// The volume behind /tmp. It is on disk, so what a build writes does not count as memory.
    scratch: String,
    /// The image's id, so a tag that moves during a session does not change what runs.
    pub image: String,
    /// What confines a command, as options of docker run.
    limits: Vec<String>,
    seconds: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    command: String,
}

/// The daemon in use when loupe started. A docker context that changes later must not send commands elsewhere.
#[derive(Clone)]
struct Docker {
    host: String,
}

impl Docker {
    /// Runs without the user's docker settings, because docker copies the proxies in them, with their passwords, into
    /// every container.
    fn command(&self) -> std::process::Command {
        let mut command = std::process::Command::new("docker");
        command.args(["--config", "/nonexistent", "--host", &self.host]).env_remove("DOCKER_CONTEXT");
        command
    }

    async fn ask(&self, args: &[&str]) -> Result<String> {
        let mut command = self.command();
        command.args(args);
        output(command).await
    }

    /// Removes the volumes of loupes that were killed.
    async fn clear_leftovers(&self) -> Result<()> {
        for volume in self.ask(&["volume", "ls", "--quiet", "--filter", "label=loupe"]).await?.lines() {
            let Some(pid) = volume.split('-').nth(1) else { continue };
            let mut ps = std::process::Command::new("ps");
            ps.args(["-p", pid]).stdin(Stdio::null());
            if ps.output().is_ok_and(|out| !out.status.success()) {
                // Another loupe may be clearing up as well.
                let _ = self.ask(&["volume", "rm", volume]).await;
            }
        }
        Ok(())
    }
}

/// Removes the container when the call ends for any reason. Killing only the docker client would leave it running.
struct Container {
    docker: Docker,
    name: String,
}

impl Drop for Container {
    fn drop(&mut self) {
        let removal = self
            .docker
            .command()
            .args(["rm", "--force", &self.name])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if let Ok(mut child) = removal {
            std::thread::spawn(move || child.wait());
        }
    }
}

/// Counts what this process named, so that names are unique.
fn name() -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    format!("loupe-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}

impl Drop for Sandbox {
    /// Waits for docker, because loupe may be about to end. A container that is still being removed keeps the volume in
    /// use, so this tries for a while. If it fails, the next loupe does it.
    fn drop(&mut self) {
        let ask = |args: &[&str]| self.docker.command().args(args).stdin(Stdio::null()).output();
        for _ in 0..10 {
            if let Ok(users) = ask(&["ps", "--all", "--quiet", "--filter", &format!("volume={}", self.scratch)]) {
                for id in String::from_utf8_lossy(&users.stdout).lines() {
                    let _ = ask(&["rm", "--force", id]);
                }
            }
            if ask(&["volume", "rm", &self.scratch]).is_ok_and(|out| out.status.success()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

async fn output(command: std::process::Command) -> Result<String> {
    let work = Command::from(command).stdin(Stdio::null()).kill_on_drop(true).output();
    let out = timeout(Duration::from_secs(15), work).await.context("docker does not answer")?;
    let out = out.context("cannot run docker")?;
    ensure!(out.status.success(), "docker: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

impl Sandbox {
    pub async fn new(target: &Path, exec: &Exec) -> Result<Self> {
        let mut context = std::process::Command::new("docker");
        context.args(["context", "inspect", "--format", "{{.Endpoints.docker.Host}}"]);
        let host = output(context).await?;
        // A remote daemon would receive commands and output, past allowed_hosts.
        ensure!(host.starts_with("unix://"), "docker runs at {host}, but exec needs a local daemon");
        let docker = Docker { host };
        let image = docker
            .ask(&["image", "inspect", "--format", "{{.Id}}", &exec.image])
            .await
            .with_context(|| format!("exec image {} is not available; loupe does not pull images", exec.image))?;
        let path = target.to_str().context("exec needs a target path that is valid utf-8")?;
        ensure!(!path.contains([',', '"', '\n']), "exec does not support , or \" in the target path");
        // The owner can read the target. Root is never used, even if it owns it.
        let meta = target.metadata()?;
        let user = if meta.uid() == 0 { "65534:65534".into() } else { format!("{}:{}", meta.uid(), meta.gid()) };
        let mount = format!("type=bind,source={path},target=/target,readonly");
        docker.clear_leftovers().await?;
        let scratch = name();
        let tmp = format!("type=volume,source={scratch},target=/tmp");
        let mut limits: Vec<String> = [
            ["--network", "none"],
            ["--cap-drop", "ALL"],
            ["--security-opt", "no-new-privileges"],
            // Docker's own filter of system calls, even if the daemon is set to use none.
            ["--security-opt", "seccomp=builtin"],
            ["--pids-limit", "512"],
            ["--cpus", "2"],
            // Without the second, the same amount again could be swapped.
            ["--memory", "2g"],
            ["--memory-swap", "2g"],
            // Otherwise docker keeps its own unbounded copy of the output on disk.
            ["--log-driver", "none"],
            ["--mount", &tmp],
            ["--env", "HOME=/tmp"],
            ["--mount", &mount],
            ["--workdir", "/target"],
            ["--user", &user],
        ]
        .concat()
        .into_iter()
        .chain(["--rm", "--init", "--read-only", "--pull=never", "--label=loupe"])
        .map(str::to_owned)
        .collect();
        limits.extend(exec.runtime.iter().flat_map(|r| ["--runtime".into(), r.clone()]));
        docker.ask(&["volume", "create", "--label=loupe", &scratch]).await?;
        // From here on, the volume goes when this does.
        let sandbox = Self { docker, scratch, image, limits, seconds: exec.timeout };
        if let Some(runtime) = &exec.runtime {
            // Better now than at the model's first command.
            let args = ["run"].into_iter().chain(sandbox.limits.iter().map(String::as_str));
            let args: Vec<&str> = args.chain(["--entrypoint", "sh", &sandbox.image, "-c", ":"]).collect();
            let started = sandbox.docker.ask(&args).await;
            started.with_context(|| format!("cannot start a container with runtime {runtime}"))?;
        }
        Ok(sandbox)
    }

    pub fn spec(&self) -> Value {
        json!({"type": "function", "function": {
            "name": "exec",
            "description": format!(
                "Run a shell command (sh) in a container. The target is at /target, read-only, and is the working \
                 directory. Only /tmp is writable, and what you put there stays for your next commands, so you can build \
                 once and go on from that, or change a copy of the target there. Processes end with their command. There \
                 is no network. The limit is {} seconds.",
                self.seconds
            ),
            "parameters": {"type": "object", "required": ["command"], "properties": {
                "command": {"type": "string"}
            }}
        }})
    }

    /// What the command prints goes to `output` as it comes.
    pub async fn run(&self, call: &Call, output: &Mutex<Bounded>) -> Result<String> {
        let args: Args = serde_json::from_value(call.args.clone())?;
        let name = name();

        let mut command = Command::from(self.docker.command());
        command
            .args(["run", "--name", &name])
            .args(&self.limits)
            .args(["--entrypoint", "sh", &self.image])
            // The outer shell joins both streams, so output stays in order and docker's own errors stay apart.
            .args(["-c", "exec sh -c \"$1\" 2>&1", "sh", &args.command])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        // Declared before the client, so it is dropped after it: first the client dies, then the container goes.
        let container = Container { docker: self.docker.clone(), name };
        let mut client = command.spawn().context("cannot run docker")?;
        let mut stdout = client.stdout.take().context("no output pipe")?;
        let mut stderr = client.stderr.take().context("no error pipe")?;
        let errors = Mutex::new(Bounded::new(2000));
        let work = async {
            tokio::try_join!(Bounded::fill(output, &mut stdout), Bounded::fill(&errors, &mut stderr))?;
            client.wait().await
        };
        let status = timeout(Duration::from_secs(self.seconds), work).await;

        let how = match status {
            Err(_) => format!("killed after {} seconds", self.seconds),
            Ok(status) => {
                let code = status?.code();
                // docker reports its own failures as 125.
                let errors = errors.into_inner().unwrap_or_else(PoisonError::into_inner);
                if code == Some(125) && !errors.is_empty() {
                    bail!("{}", errors.text().trim());
                }
                code.map_or("no exit code".into(), |c| format!("exit {c}"))
            }
        };
        let text = output.lock().unwrap_or_else(PoisonError::into_inner).ended(&how);
        drop(client);
        drop(container);
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    // The tests below need a local docker with alpine:3. Run them with `cargo test -- --ignored`.

    async fn sandbox(timeout: u64) -> (tempfile::TempDir, Sandbox) {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.txt"), "hello\n").unwrap();
        let exec = Exec { image: "alpine:3".into(), timeout, runtime: None };
        let sandbox = Sandbox::new(&tmp.path().canonicalize().unwrap(), &exec).await.unwrap();
        (tmp, sandbox)
    }

    async fn run(sandbox: &Sandbox, command: &str) -> String {
        let call = Call { id: String::new(), name: "exec".into(), args: json!({"command": command}) };
        sandbox.run(&call, &Mutex::new(Bounded::new(4000))).await.unwrap()
    }

    /// Containers whose command line contains `marker`.
    async fn running(marker: &str) -> bool {
        let mut ps = std::process::Command::new("docker");
        ps.args(["ps", "--no-trunc", "--filter", "label=loupe", "--format", "{{.Command}}"]);
        output(ps).await.unwrap().contains(marker)
    }

    async fn gone(marker: &str) {
        for _ in 0..50 {
            if !running(marker).await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        panic!("the container is still running");
    }

    #[tokio::test]
    #[ignore = "needs docker"]
    async fn reads_the_target_and_reports_the_exit_code() {
        let (_tmp, s) = sandbox(30).await;
        assert_eq!(run(&s, "cat a.txt; echo oops >&2; echo end; exit 3").await, "hello\noops\nend\n[exit 3]\n");
        assert_eq!(run(&s, "echo 'echo built' > /tmp/x && chmod +x /tmp/x").await, "[exit 0]\n");
        assert_eq!(run(&s, "/tmp/x").await, "built\n[exit 0]\n");
    }

    #[tokio::test]
    #[ignore = "needs docker"]
    async fn what_commands_wrote_goes_with_the_session() {
        // No process has this id, so this looks like the volume of a loupe that was killed.
        let left = "loupe-99999999-0";
        let (_tmp, s) = sandbox(30).await;
        s.docker.ask(&["volume", "create", "--label=loupe", left]).await.unwrap();
        let (_tmp2, other) = sandbox(30).await;
        run(&s, "echo mine > /tmp/x").await;
        assert!(run(&other, "cat /tmp/x").await.contains("No such file"));
        let volumes = || other.docker.ask(&["volume", "ls", "--quiet", "--filter", "label=loupe"]);
        let before = volumes().await.unwrap();
        assert!(before.lines().any(|v| v == s.scratch) && !before.lines().any(|v| v == left), "{before}");
        let scratch = s.scratch.clone();
        drop(s);
        assert!(!volumes().await.unwrap().lines().any(|v| v == scratch));
    }

    #[tokio::test]
    #[ignore = "needs docker"]
    async fn is_confined() {
        let (tmp, s) = sandbox(30).await;
        let out = run(
            &s,
            "echo x > a.txt; echo x > new; echo x > /etc/x; id -u; ls /sys/class/net; grep CapEff /proc/self/status",
        )
        .await;
        assert_eq!(out.matches("Read-only file system").count(), 3, "{out}");
        assert!(!out.contains("\n0\n") && out.contains("CapEff:\t0000000000000000"), "{out}");
        assert!(!out.contains("eth0"), "{out}");
        assert!(run(&s, "wget -T 2 -O- http://1.1.1.1").await.contains("unreachable"));
        assert_eq!(std::fs::read_to_string(tmp.path().join("a.txt")).unwrap(), "hello\n");
    }

    /// To see that proxies stay out, run this with a DOCKER_CONFIG that has some.
    #[tokio::test]
    #[ignore = "needs docker"]
    async fn nothing_of_the_host_is_in_the_environment() {
        let (_tmp, s) = sandbox(30).await;
        let out = run(&s, "env | cut -d= -f1 | sort | tr '\\n' ' '").await;
        assert_eq!(out, "HOME HOSTNAME PATH PWD SHLVL \n[exit 0]\n");
    }

    #[tokio::test]
    #[ignore = "needs docker"]
    async fn the_kernel_is_filtered_and_memory_is_limited() {
        let (_tmp, s) = sandbox(30).await;
        let out = run(&s, "grep Seccomp: /proc/self/status; cat /sys/fs/cgroup/memory.swap.max; unshare -U true").await;
        assert!(out.starts_with("Seccomp:\t2\n0\n") && out.contains("Operation not permitted"), "{out}");
    }

    #[tokio::test]
    #[ignore = "needs docker"]
    async fn a_runtime_has_to_work_from_the_start() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().canonicalize().unwrap();
        let exec = |runtime: &str| Exec { image: "alpine:3".into(), timeout: 30, runtime: Some(runtime.into()) };
        let sandbox = Sandbox::new(&target, &exec("runc")).await.unwrap();
        assert_eq!(run(&sandbox, "echo x").await, "x\n[exit 0]\n");
        let e = Sandbox::new(&target, &exec("no-such")).await.err().unwrap();
        assert!(format!("{e:#}").contains("with runtime no-such"), "{e:#}");
    }

    #[tokio::test]
    #[ignore = "needs docker"]
    async fn a_timeout_kills_the_container_and_keeps_the_output() {
        // The time counts from docker's start, which can take seconds on a busy machine.
        let (_tmp, s) = sandbox(12).await;
        assert_eq!(run(&s, "echo start; sleep 7071").await, "start\n[killed after 12 seconds]\n");
        gone("sleep 7071").await;
        let out = run(&s, "yes | head -c 1000000").await;
        assert!(out.len() < 4200 && out.contains("bytes left out"), "{} {}", out.len(), &out[..out.len().min(80)]);
    }

    #[tokio::test]
    #[ignore = "needs docker"]
    async fn stopping_a_call_removes_the_container() {
        let (_tmp, s) = sandbox(60).await;
        let call = Call { id: String::new(), name: "exec".into(), args: json!({"command": "sleep 7072"}) };
        let (began, printed) = (Instant::now(), Mutex::new(Bounded::new(10)));
        tokio::select! {
            _ = s.run(&call, &printed) => panic!("it should still run"),
            _ = async {
                while !running("sleep 7072").await {
                    assert!(began.elapsed() < Duration::from_secs(20), "it never started");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            } => {}
        }
        // The container is still going away.
        let (docker, scratch) = (s.docker.clone(), s.scratch.clone());
        drop(s);
        assert!(!docker.ask(&["volume", "ls", "--quiet"]).await.unwrap().lines().any(|v| v == scratch));
        gone("sleep 7072").await;
    }

    #[tokio::test]
    #[ignore = "needs docker"]
    async fn a_missing_image_is_an_error() {
        let exec = Exec { image: "loupe-no-such-image".into(), timeout: 5, runtime: None };
        let e = Sandbox::new(Path::new("/tmp"), &exec).await.err().unwrap();
        assert!(e.to_string().contains("not available"), "{e}");
    }
}
