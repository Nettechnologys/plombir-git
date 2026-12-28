//! The network of an agent run's job, on a live Docker daemon (ADR-0001 D8,
//! card_497ae4d54439).
//!
//! `#[ignore]`d like the other Docker tests: run with `--ignored` where a
//! daemon and the `alpine:3` and `ubuntu:24.04` images are at hand. The proxy
//! image is built here from this crate's own binary, so what runs as the
//! sidecar is the code under test, not a published release.
//!
//! The job is the external runner's own path (`rg_runner::run_job_docker`);
//! the embedded runner calls the same `rg_process::egress::start` and the same
//! container arguments.

#![cfg(unix)]

use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use rg_process::egress::EgressPolicy;

fn docker(args: &[&str]) -> std::process::Output {
    Command::new("docker")
        .args(args)
        .output()
        .expect("docker runs")
}

fn docker_ok(args: &[&str]) -> String {
    let output = docker(args);
    assert!(
        output.status.success(),
        "docker {args:?}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// The proxy image: `ubuntu:24.04` with this build's `plombir-git-runner` where
/// the instance's image keeps it. Built once per test process.
fn proxy_image() -> &'static str {
    static IMAGE: OnceLock<String> = OnceLock::new();
    IMAGE.get_or_init(|| {
        let context = tempfile::tempdir().unwrap();
        std::fs::copy(
            env!("CARGO_BIN_EXE_plombir-git-runner"),
            context.path().join("plombir-git-runner"),
        )
        .unwrap();
        std::fs::write(
            context.path().join("Dockerfile"),
            "FROM ubuntu:24.04\nCOPY plombir-git-runner /usr/local/bin/plombir-git-runner\n",
        )
        .unwrap();
        let tag = format!("plombir-egress-test:{}", std::process::id());
        docker_ok(&["build", "-q", "-t", &tag, context.path().to_str().unwrap()]);
        tag
    })
}

/// A web server on the daemon's default network answering `reached-<name>`;
/// its container name and address.
struct Target {
    name: String,
    ip: String,
}

impl Target {
    fn start(label: &str) -> Self {
        let name = format!("plombir-egress-target-{label}-{}", std::process::id());
        let _stale = docker(&["rm", "-f", &name]);
        docker_ok(&[
            "run",
            "-d",
            "--name",
            &name,
            "alpine:3",
            "sh",
            "-c",
            &format!(
                "body=reached-{label}; while true; do printf 'HTTP/1.1 200 OK\\r\\n\
                 Content-Length: %s\\r\\nConnection: close\\r\\n\\r\\n%s' \
                 \"${{#body}}\" \"$body\" | nc -l -p 8080 >/dev/null; done"
            ),
        ]);
        // Owned from here on, so a failed lookup below still removes it.
        let mut target = Self {
            name,
            ip: String::new(),
        };
        let name = target.name.clone();
        // A container started with `-d` may not have its address yet.
        let mut ip = String::new();
        for _ in 0..100 {
            ip = docker_ok(&[
                "inspect",
                "--format",
                "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}",
                &name,
            ]);
            if ip.parse::<std::net::IpAddr>().is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            ip.parse::<std::net::IpAddr>().is_ok(),
            "{name} has no address on the default network: {ip}"
        );
        target.ip = ip;
        target
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        let _removed = docker(&["rm", "-f", &self.name]);
    }
}

fn container_name(label: &str) -> String {
    format!("plombir-egress-job-{label}-{}", std::process::id())
}

async fn run(name: &str, script: &str, policy: &EgressPolicy) -> (i32, String) {
    let workspace = tempfile::tempdir().unwrap();
    let outcome = rg_runner::run_job_docker(
        "alpine:3",
        script,
        &[],
        workspace.path(),
        name,
        &rg_runner::JobLimits::default(),
        rg_process::live_log::LiveOutput::channel().0,
        Some(policy),
        Default::default(),
    )
    .await;
    // Shown with `--no-capture`: what each probe in the job answered.
    eprintln!("--- job {name} exited {}:\n{}", outcome.0, outcome.1);
    outcome
}

fn line<'a>(log: &'a str, key: &str) -> &'a str {
    log.lines()
        .find(|line| line.starts_with(&format!("{key}:")))
        .unwrap_or_else(|| panic!("no `{key}:` line in the log:\n{log}"))
}

/// What the job can reach: the one target the list names, through the
/// proxy. Not the other target, not the allowed one without the proxy, not
/// an IPv6 address, not a name the job maps itself, and no name at all
/// through DNS.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Docker daemon and the alpine:3 and ubuntu:24.04 images"]
async fn an_agent_job_reaches_its_allowlist_and_nothing_else() {
    let allowed = Target::start("allowed");
    let other = Target::start("other");
    let policy = EgressPolicy {
        allow: vec![
            format!("{}:8080", allowed.ip),
            // On the list, but only the proxy resolves it — to nothing.
            "spoofed.invalid:8080".to_string(),
        ],
        proxy_image: proxy_image().to_string(),
    };
    let (a, b) = (&allowed.ip, &other.ip);
    let script = format!(
        r#"set +e
echo "proxied-allowed: $(wget -q -T 10 -O- http://{a}:8080/ 2>&1)"
echo "proxied-other: $(wget -q -T 10 -O- http://{b}:8080/ 2>&1)"
echo "proxied-name: $(wget -q -T 10 -O- http://example.com/ 2>&1)"
echo "direct-allowed: $(wget -q -T 5 -Y off -O- http://{a}:8080/ 2>&1)"
echo "direct-other: $(wget -q -T 5 -Y off -O- http://{b}:8080/ 2>&1)"
echo "direct-ipv6: $(wget -q -T 5 -Y off -O- 'http://[2606:4700:4700::1111]/' 2>&1)"
echo "direct-internet: $(wget -q -T 5 -Y off -S -O- http://1.1.1.1/ 2>&1 | head -n 3 | tr '\n' ' ')"
echo "{b} spoofed.invalid" >> /etc/hosts 2>/dev/null
echo "spoofed: $(wget -q -T 10 -O- http://spoofed.invalid:8080/ 2>&1)"
echo "dns: $(nslookup example.com 2>&1 | tr '\n' ' ')"
echo "ipv6-addresses: $(grep -v ' lo$' /proc/net/if_inet6 2>/dev/null | tr '\n' ' ')"
echo "done: yes"
"#
    );
    let name = container_name("reach");
    let (code, log) = run(&name, &script, &policy).await;
    assert_eq!(code, 0, "{log}");
    assert!(line(&log, "done").contains("yes"), "{log}");

    // This one also proves the job finds its proxy by name: the proxy
    // variables name `plombir-egress`. (`nslookup` of it is no proof either
    // way — on a host whose resolv.conf carries a search domain, busybox asks
    // for the expanded name.)
    assert!(
        line(&log, "proxied-allowed").contains("reached-allowed"),
        "the allowed target was not reachable through the proxy:\n{log}"
    );
    for key in [
        "proxied-other",
        "proxied-name",
        "direct-allowed",
        "direct-other",
        "direct-ipv6",
        "spoofed",
    ] {
        let seen = line(&log, key);
        assert!(
            !seen.contains("reached-") && !seen.contains("<html") && !seen.contains("<!doctype"),
            "{key} got through: {seen}\n{log}"
        );
    }
    // An address on the internet, not on the list, without the proxy: on an
    // internal network there is no route to it at all. (The targets above sit
    // on another bridge, which Docker isolates anyway; this one tells an
    // internal network from an ordinary one.)
    assert!(
        line(&log, "direct-internet").contains("unreachable"),
        "the job reached the internet directly:\n{log}"
    );
    assert!(
        line(&log, "proxied-other").contains("403"),
        "the proxy did not refuse the other target:\n{log}"
    );
    let dns = line(&log, "dns");
    assert!(
        !dns.contains("Name:") || dns.contains("can't resolve"),
        "an outside name resolved inside the job: {dns}"
    );
    assert_eq!(
        line(&log, "ipv6-addresses").trim(),
        "ipv6-addresses:",
        "the job has an IPv6 address off loopback:\n{log}"
    );

    // The proxy and the network went with the job.
    assert_eq!(
        docker_ok(&["ps", "-aq", "--filter", &format!("name={name}")]),
        ""
    );
    assert_eq!(
        docker_ok(&[
            "network",
            "ls",
            "-q",
            "--filter",
            &format!("name={name}-net")
        ]),
        ""
    );
}

/// The proxy stopped while the job runs: the job's connections fail from
/// then on, and the job fails saying why — even when its own command exits
/// 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Docker daemon and the alpine:3 and ubuntu:24.04 images"]
async fn a_stopped_proxy_fails_the_job_with_its_reason() {
    let allowed = Target::start("stopped");
    let policy = EgressPolicy {
        allow: vec![format!("{}:8080", allowed.ip)],
        proxy_image: proxy_image().to_string(),
    };
    let name = container_name("stop");
    let proxy = format!("{name}-svc-egress");
    let script = format!(
        r#"set +e
for i in $(seq 1 60); do [ -e /tmp/go ] && break; sleep 0.5; done
echo "after-stop: $(wget -q -T 5 -O- http://{}:8080/ 2>&1)"
exit 0
"#,
        allowed.ip
    );
    let job = {
        let name = name.clone();
        let policy = policy.clone();
        tokio::spawn(async move { run(&name, &script, &policy).await })
    };
    // Wait until the job's container runs, then stop its proxy and let it go.
    let mut running = false;
    for _ in 0..240 {
        if docker(&["exec", &name, "true"]).status.success() {
            running = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(running, "the job's container never started");
    docker_ok(&["stop", "-t", "1", &proxy]);
    docker_ok(&["exec", &name, "touch", "/tmp/go"]);
    let (code, log) = job.await.unwrap();
    assert_ne!(code, 0, "a job whose proxy stopped succeeded:\n{log}");
    assert!(log.contains("egress proxy stopped"), "{log}");
    assert!(!line(&log, "after-stop").contains("reached-"), "{log}");
}

/// A proxy that cannot start fails the job before its script runs: the job
/// never runs on an open network instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Docker daemon and the alpine:3 image"]
async fn a_proxy_that_cannot_start_fails_the_job_before_it_runs() {
    let policy = EgressPolicy {
        allow: vec!["example.com".to_string()],
        proxy_image: "plombir-egress-test-missing:none".to_string(),
    };
    let name = container_name("missing");
    let (code, log) = run(&name, "echo the-script-ran", &policy).await;
    assert_ne!(code, 0, "{log}");
    assert!(log.contains("egress proxy's image"), "{log}");
    assert!(!log.contains("the-script-ran"), "{log}");
    assert_eq!(
        docker_ok(&[
            "network",
            "ls",
            "-q",
            "--filter",
            &format!("name={name}-net")
        ]),
        "",
        "the internal network outlived the refusal"
    );
}
