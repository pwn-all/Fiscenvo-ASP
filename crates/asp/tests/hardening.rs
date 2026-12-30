//! Container hardening, checked on what is committed (CIS Docker Benchmark 4.1/5.3/5.12/5.25, Kubernetes Pod
//! Security Standard "restricted"): the image runs as a non-root user from a distroless base without a shell;
//! every container of ours in docker-compose.yml runs read-only, without capabilities and without privilege
//! escalation; every Kubernetes workload is non-root, read-only, drops all capabilities, uses the runtime's
//! seccomp profile and mounts no service account token. `scripts/check-image.sh` checks the built image itself.
//! And the workflows: what has to come before a release is public, and what goes into it.

fn read(path: &str) -> String {
    std::fs::read_to_string(format!("{}/../../{path}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

/// The top-level blocks of a YAML document (`services:` children or `---` documents), crudely: enough for
/// files we write ourselves, without a YAML parser.
fn blocks(text: &str, indent: usize) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = vec![];
    let prefix = " ".repeat(indent);
    for line in text.lines() {
        // `name:` or `name: &anchor` at exactly this indentation.
        let key = line.trim_end();
        let starts = line.starts_with(&prefix)
            && line.len() > indent
            && !line[indent..].starts_with([' ', '#', '-'])
            && (key.ends_with(':') || key.split_once(": &").is_some_and(|(_, a)| !a.contains(' ')));
        if starts {
            out.push((key.trim().trim_end_matches(':').to_string(), String::new()));
        } else if let Some(last) = out.last_mut()
            && (line.starts_with(&format!("{prefix} ")) || line.trim().is_empty())
        {
            last.1.push_str(line);
            last.1.push('\n');
        }
    }
    out
}

#[test]
fn the_image_is_distroless_non_root_and_has_no_shell() {
    let d = read("Dockerfile");
    let final_stage = d.rsplit("\nFROM ").next().unwrap();
    assert!(final_stage.starts_with("gcr.io/distroless/"), "a distroless runtime image (no shell, no package manager)");
    assert!(final_stage.contains(":nonroot"), "the nonroot variant");
    assert!(final_stage.contains("\nUSER nonroot"), "runs as nonroot");
    assert!(!final_stage.contains("RUN "), "nothing runs in the runtime stage (there is no shell to run it)");
    assert!(!d.contains("ADD http"), "no remote ADD");
    assert!(d.contains("--locked"), "builds from Cargo.lock");
    for from in d.lines().filter(|l| l.starts_with("FROM ")) {
        assert!(from.contains("@sha256:"), "a base image pinned by digest: {from}");
    }
}

#[test]
fn every_container_of_ours_in_compose_is_read_only_without_capabilities_or_new_privileges() {
    let compose = read("docker-compose.yml");
    let services = compose.split("\nservices:\n").nth(1).unwrap();
    let anchors: Vec<(String, String)> =
        blocks(&compose, 0).into_iter().filter(|(k, _)| k.starts_with("x-asp")).collect();
    let mut ours = 0;
    for (name, body) in blocks(services, 2) {
        if name == "volumes" {
            continue;
        }
        // Anchored settings count as the service's own.
        let mut text = body.clone();
        for a in ["asp-prod", "asp"] {
            if body.lines().any(|l| l.trim() == format!("<<: *{a}")) {
                let anchor = anchors.iter().find(|(k, _)| k.ends_with(&format!("&{a}"))).expect(a);
                text.push_str(&anchor.1);
            }
        }
        let image_ours = text.contains("fiscenvo-asp") || text.contains("ASP_IMAGE") || body.contains("<<: *asp");
        if !image_ours {
            continue;
        }
        ours += 1;
        assert!(text.contains("read_only: true"), "{name}: read_only");
        assert!(text.contains("cap_drop: [ALL]"), "{name}: cap_drop ALL");
        assert!(text.contains("no-new-privileges:true"), "{name}: no-new-privileges");
        assert!(!text.contains("privileged: true") && !text.contains("cap_add"), "{name}: no privileges added");
        assert!(!text.contains("network_mode: host"), "{name}: no host network");
    }
    assert!(ours >= 8, "found our services ({ours})");
}

#[test]
fn each_production_compose_service_gets_only_its_own_secrets() {
    let compose = read("docker-compose.yml");
    let anchor = blocks(&compose, 0).into_iter().find(|(k, _)| k.contains("&asp-prod")).unwrap().1;
    assert!(!anchor.contains("env_file:") && !anchor.contains("ASP_SECRETS_DIR"), "no secret shared by every service");
    let services = compose.split("\nservices:\n").nth(1).unwrap();
    let prod: Vec<_> = blocks(services, 2).into_iter().filter(|(k, _)| k.starts_with("prod-")).collect();
    assert_eq!(prod.len(), 6, "migrate, api, ap, smp, worker, cli");
    for (name, body) in prod {
        let own = name.trim_start_matches("prod-");
        assert!(body.contains(&format!("ASP_SECRETS_DIR}}/{own}.env\"")), "{name}: its own secret values");
        assert!(
            body.contains(&format!("ASP_SECRETS_DIR}}/{own}\", target: /run/secrets/asp")),
            "{name}: its own files"
        );
        assert_eq!(body.matches("ASP_SECRETS_DIR}/").count(), 2, "{name}: no other service's secrets");
        // A service's own environment replaces the anchor's: production stays forced.
        assert!(!body.contains("environment:") || body.contains("PEPPOL_STAGE: production"), "{name}");
        // The migration's session lock needs PostgreSQL itself, whatever the shared settings say about PgBouncer.
        assert_eq!(name == "prod-migrate", body.contains("DATABASE_PGBOUNCER: \"off\""), "{name}");
        // The operator's commands print keys; and `up` does not run them.
        assert_eq!(name == "prod-cli", body.contains("logging: { driver: none }"), "{name}");
        assert_eq!(name == "prod-cli", body.contains("profiles: [\"prod-cli\"]"), "{name}");
    }
    // Compose interpolates all services before applying `--profile prod`, so dev-only services must not use `:?`.
    assert!(
        !compose.lines().any(|l| !l.trim_start().starts_with('#') && l.contains(":?")),
        "no `:?` interpolation that breaks `--profile prod` without dev vars"
    );
}

/// `up -d --wait` says whether the new container has got there, and `migrate` whether prod-api and prod-ap will start.
#[test]
fn compose_knows_when_a_production_service_is_ready_and_its_migration_has_the_limits_too() {
    let compose = read("docker-compose.yml");
    let check = blocks(&compose, 0).into_iter().find(|(k, _)| k.contains("&asp-ready")).unwrap().1;
    assert!(check.contains("\n") && check.contains("  test: [\"CMD\", \"/usr/local/bin/fiscenvo-asp\", \"ready\"]\n"));
    let timeout = check.split("timeout: ").nth(1).unwrap().split("s\n").next().unwrap().parse::<u64>().unwrap();
    assert!(timeout > fiscenvo_asp::READY_WITHIN.as_secs() + 1, "the command has its say first: {timeout}");
    assert!(!check.contains("start_interval"), "Docker Engine 24 does not know it");
    let services = compose.split("\nservices:\n").nth(1).unwrap();
    for (name, body) in blocks(services, 2).into_iter().filter(|(k, _)| k.starts_with("prod-")) {
        let runs = !["prod-migrate", "prod-cli"].contains(&name.as_str());
        assert_eq!(runs, body.contains("\n    healthcheck: *asp-ready\n"), "{name}");
        assert_eq!(!runs, body.contains("\n    init: true\n"), "{name}: Ctrl-C ends a command");
        let limits = body.contains("\n    env_file: [deploy/peppol.env, \"${ASP_PROD_ENV_FILE:-");
        assert_eq!(name != "prod-cli", limits, "{name}: what Peppol asks for, and then the operator's own settings");
    }
}

#[test]
fn no_network_policy_of_the_base_opens_a_whole_private_range() {
    let text = read("deploy/k8s/network-policies.yaml");
    for line in text.lines().filter(|l| l.contains("cidr:") && !l.trim_start().starts_with('#')) {
        let cidr = line.split("cidr:").nth(1).unwrap().trim().trim_end_matches(['}', ' ']).to_string();
        for private in ["10.", "172.16.", "192.168.", "169.254.", "100.64."] {
            assert!(!cidr.starts_with(private), "an allowed private range: {line}");
        }
    }
}

#[test]
fn every_kubernetes_workload_meets_the_restricted_pod_security_standard() {
    let dir = format!("{}/../../deploy/k8s", env!("CARGO_MANIFEST_DIR"));
    let mut workloads = 0;
    for e in std::fs::read_dir(&dir).unwrap() {
        let p = e.unwrap().path();
        let text = std::fs::read_to_string(&p).unwrap();
        for doc in text.split("\n---") {
            if !doc.lines().any(|l| {
                matches!(
                    l,
                    "kind: Deployment" | "kind: Job" | "kind: CronJob" | "kind: StatefulSet" | "kind: DaemonSet"
                )
            }) {
                continue;
            }
            workloads += 1;
            let f = p.file_name().unwrap().to_string_lossy();
            for need in [
                "runAsNonRoot: true",
                "readOnlyRootFilesystem: true",
                "allowPrivilegeEscalation: false",
                "capabilities: { drop: [\"ALL\"] }",
                "seccompProfile: { type: RuntimeDefault }",
                "automountServiceAccountToken: false",
            ] {
                assert!(doc.contains(need), "{f}: {need}");
            }
            for never in ["privileged: true", "hostNetwork: true", "hostPID: true", "hostPath:", "runAsUser: 0"] {
                assert!(!doc.contains(never), "{f}: {never}");
            }
            assert!(doc.contains("resources:") && doc.contains("limits:"), "{f}: resource limits");
            if doc.lines().any(|l| matches!(l, "kind: Job" | "kind: CronJob")) {
                assert!(doc.contains("activeDeadlineSeconds:"), "{f}: Job sets activeDeadlineSeconds");
            }
        }
    }
    assert!(workloads >= 6, "found the workloads ({workloads})");
}

/// What becomes of a block of commands from the documents when its reader pastes it: whether it went well, and what was called,
/// with programs in the place of the real ones that only write that down. The first call with `fails` in it fails, and all like
/// it; `migrated` is the migration's Job on Kubernetes, `starting` a worker that does not get ready.
fn pasted(block: &str, fails: &str) -> (bool, Vec<String>) {
    let programs = r#"
        call() { local it="$* ${ASP_IMAGE:-}"; echo "$it" >> calls; [ -z "$FAILS" ] || [[ "$it" != *"$FAILS"* ]]; }
        for p in install systemd-run systemctl cp rm curl read; do eval "$p() { call $p \"\$@\"; }"; done
        # (Two workers; each container has an address.)
        docker() {
          case "$*" in
            *' ps -aq prod-worker') echo prod-worker-1 prod-worker-2 ;;
            *' ps -aq '*) echo "${*: -1}-1" ;;
            *' ps -a --format '*) call docker "$@" || return
              for s; do case $s in
                prod-worker) echo prod-worker-1 healthy; echo "prod-worker-2 $([ "$FAILS" = starting ] && echo starting || echo healthy)" ;;
                prod-*) echo "$s-1 healthy" ;;
              esac; done ;;
            inspect*) echo "ip-of-${*: -1} 10.0.0.9 " ;;
            logs*) ;;
            *) call docker "$@" ;;
          esac
        }
        sleep() { :; }
        # (The pods cannot be read at first, then there is an old one, then none.)
        pods() { call listing; echo >> asked; case $(($(wc -l < asked) % 3)) in 1) return 1 ;; 2) echo a Terminating ;; esac; }
        kubectl() {
          case "$*" in
            *' get pods') pods ;;
            *'{.status.conditions[*].type}') [ ! -e looked ] || echo Complete; : > looked ;;
            *'{.status.succeeded}') [ "$FAILS" = migrated ] || echo 1 ;;
            *) call kubectl "$@" ;;
          esac
        }"#;
    let dir = std::env::temp_dir().join(format!("asp-pasted-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut bash = std::process::Command::new("bash");
    let run = bash.args(["-c", &format!("{programs}\n{block}")]).env("FAILS", fails).env_remove("ASP_IMAGE");
    let run = run.current_dir(&dir).output().unwrap();
    let calls = std::fs::read_to_string(dir.join("calls")).unwrap().lines().map(String::from).collect();
    std::fs::remove_dir_all(dir).unwrap();
    (run.status.success(), calls)
}

/// An older worker cannot do all that newer nodes take, so none of these starts before the last of those has gone; and what fails
/// ends the block, as the programs of the new release refuse the older schema, and `systemctl restart` does not say so.
#[test]
fn each_block_of_an_upgrade_goes_in_its_order_and_ends_at_what_fails() {
    let text = read("docs/DEPLOYMENT.md");
    let part = text.split("\n## Upgrades\n").nth(1).unwrap().split("\n### From 2.0.1\n").next().unwrap();
    let blocks: Vec<_> = part.split("```sh\n").skip(1).map(|b| b.split("```").next().unwrap()).collect();
    let [one, hosts, hosts_back, compose, compose_back, kubernetes, kubernetes_back] = blocks[..] else {
        panic!("{} blocks", blocks.len())
    };
    // By name: without one it takes away whatever does not run, as the reader's own database that was stopped for a copy.
    let ours = "--profile prod rm -f prod-worker prod-ap prod-smp prod-api ";
    // The way back has its functions from the block before it.
    let ready = hosts.split("\ninstall ").next().unwrap();
    let rollout = kubernetes.split("\nhold ").next().unwrap();
    let up = |services: &str| {
        format!("docker compose --profile prod up -d --no-deps --wait --wait-timeout 120 {services} ghcr.io/")
    };
    let up = ["prod-worker", "prod-ap prod-smp", "prod-api"].map(up);
    let up = up.each_ref().map(String::as_str);
    let resumed = ["asp-worker", "asp-ap deployment/asp-smp", "asp-api"].map(|d| format!("resume deployment/{d} "));
    let resumed = resumed.each_ref().map(String::as_str);
    let held =
        ["worker", "ap", "smp", "api"].map(|d| format!("patch deployment/asp-{d} -p {{\"spec\":{{\"paused\":true}}}}"));
    let held = held.each_ref().map(String::as_str);
    // Whoever puts the upgrade off after this has failed keeps the programs of the present release, whatever starts again.
    let (new, migrate) =
        ("install -m 0755 fiscenvo-asp /usr/local/bin/fiscenvo-asp.new", "/usr/local/bin/fiscenvo-asp.new migrate");
    // Until what the older access point, and then the older worker, cannot do is through ("Back to 2.1 or 2.0.1").
    let stops =
        ["read -rp To 2.0.1 only when the query is empty", "read -rp To 2.1 or 2.0.1 only when the query is empty"];
    for (block, steps) in [
        (
            one.to_string(),
            &[new, migrate, "install -m 0755 fiscenvo-asp asp-", "restart fiscenvo-asp", ":9090/readyz"][..],
        ),
        (
            hosts.to_string(),
            &[
                new,
                migrate,
                "install -m 0755 fiscenvo-asp asp-",
                "restart asp-worker",
                ":9094/readyz",
                "restart asp-ap asp-smp",
                ":9092/readyz",
                ":9093/readyz",
                "restart asp-api",
                ":9091/readyz",
            ],
        ),
        (
            format!("{ready}\n{hosts_back}"),
            &[
                "install -m 0755 asp-api /",
                "restart asp-api",
                ":9091/readyz",
                stops[0],
                "install -m 0755 asp-ap asp-smp /",
                "restart asp-ap asp-smp",
                ":9092/readyz",
                ":9093/readyz",
                stops[1],
                "install -m 0755 asp-worker fiscenvo-asp /",
                "restart asp-worker",
                ":9094/readyz",
            ],
        ),
        // (Compose may say that all are there when the time is over: so each container is looked at.)
        (
            compose.to_string(),
            &[
                ours,
                "cp -r ",
                "run --rm prod-migrate ghcr.io/",
                up[0],
                "{{.Health}} prod-worker ",
                "starting",
                up[1],
                "{{.Health}} prod-ap prod-smp ",
                up[2],
                "{{.Health}} prod-api ",
            ],
        ),
        // With the older files in their place, and the older image, no later command goes forward unasked.
        // The older ones have no health check: each container is asked, both workers too.
        (
            compose_back.to_string(),
            &[
                ours,
                "/docker-compose.yml ../fiscenvo-asp-",
                up[2],
                "ip-of-prod-api-1:9090/readyz",
                stops[0],
                up[1],
                "ip-of-prod-ap-1:9090/readyz",
                "ip-of-prod-smp-1:9090/readyz",
                stops[1],
                up[0],
                "ip-of-prod-worker-1:9090/readyz",
                "ip-of-prod-worker-2:9090/readyz",
            ],
        ),
        (
            kubernetes.to_string(),
            &[
                held[0],
                held[1],
                held[2],
                held[3],
                "delete job asp-migrate",
                "apply -k ",
                "migrated",
                resumed[0],
                "status deployment/asp-worker ",
                resumed[1],
                "status deployment/asp-ap ",
                "status deployment/asp-smp ",
                resumed[2],
                "status deployment/asp-api ",
            ],
        ),
        (
            format!("{rollout}\n{kubernetes_back}"),
            &[
                held[0],
                held[1],
                held[2],
                held[3],
                "delete job asp-migrate",
                "apply -k ",
                resumed[2],
                "status deployment/asp-api ",
                stops[0],
                resumed[1],
                "status deployment/asp-ap ",
                "status deployment/asp-smp ",
                stops[1],
                resumed[0],
                "status deployment/asp-worker ",
            ],
        ),
    ] {
        let when = |calls: &[String], step: &str| calls.iter().position(|call| call.contains(step));
        let (went, calls) = pasted(&block, "");
        let called = steps.iter().filter(|s| !["migrated", "starting"].contains(s));
        let at: Vec<_> = called.map(|s| when(&calls, s)).collect();
        assert!(went && !at.contains(&None) && at.is_sorted(), "{steps:?} in this order: {calls:#?}");
        for (i, step) in steps.iter().enumerate() {
            let (went, calls) = pasted(&block, step);
            let after = steps[i + 1..].iter().find(|later| when(&calls, later).is_some());
            assert!(!went && after.is_none(), "{after:?} although {step} has failed: {calls:#?}");
        }
        // Compose runs `migrate` once more for a plain `up`, and up to 2.29.0 recreates everything that `--no-deps` has started.
        let plain = calls.iter().find(|call| call.contains(" up ") && !call.contains(" --no-deps --wait "));
        assert_eq!(plain, None);
        if when(&calls, "kubectl apply ").is_some() {
            // Old pods still answer for a while: each service waits until a list of the pods has none any more.
            let listed = |calls: &[String]| calls.iter().filter(|call| call.starts_with("listing")).count();
            let after = resumed.each_ref().map(|r| calls.iter().skip(when(&calls, r).unwrap()));
            for after in after {
                let next =
                    after.skip(1).take_while(|call| !call.contains(" resume ") && !call.contains("read ")).cloned();
                assert_eq!(listed(&next.collect::<Vec<_>>()), 3, "{calls:#?}");
            }
            // A pod whose image cannot be pulled never ends: the reader has to see it.
            let seen = when(&calls, "get pods -l job-name=asp-migrate ").is_some();
            assert_eq!(seen, steps.contains(&"migrated"));
        }
    }
}

/// The commands of "Certificate rotation", with every copy that DEPLOYMENT.md has its reader make.
#[test]
fn a_renewed_certificate_takes_the_place_of_every_copy_of_the_old_one() {
    let dir = std::env::temp_dir().join(format!("asp-rotation-{}", std::process::id()));
    let deployment = read("docs/DEPLOYMENT.md");
    let table =
        deployment.split("\n| Service | `<service>.env` | Files |\n").nth(1).unwrap().split("\n\n").next().unwrap();
    let mut copies = vec![];
    for row in table.lines().skip(1) {
        let (row, files) = row.rsplit_once(" | ").unwrap();
        let service = dir.join("secrets").join(row.split('`').nth(1).unwrap());
        std::fs::create_dir_all(&service).unwrap();
        let files = files.split('`').filter(|f| f.ends_with(".pem") || f.ends_with(".key"));
        copies.extend(files.map(|f| service.join(f)));
    }
    assert!(copies.len() >= 15, "found the table ({copies:?})");
    copies.iter().for_each(|copy| std::fs::write(copy, "old").unwrap());
    for (pair, age) in [("ap", "old"), ("ap", "new"), ("smp", "new")] {
        for x in ["pem", "key"] {
            std::fs::write(dir.join(format!("{pair}-{age}.{x}")), age).unwrap();
        }
    }
    let operations = read("docs/OPERATIONS.md");
    let commands = |after: &str| {
        let block = operations.split(&format!("\n{after}\n\n```sh\n")).nth(1).unwrap_or_else(|| panic!("no {after}"));
        block.split("```").next().unwrap().to_string()
    };
    // (Without the owner of a file, which nobody but root can give away, and with nothing to restart.)
    let script = [
        "set -eu; S=$PWD/secrets; put() { cp \"$2\" \"$S/$1/$3\"; }; restart() { :; }".to_string(),
        commands("The SMP's in step 4:"),
        commands("Step 2, when every `asp-ap` holds both pairs:"),
    ];
    let out = std::process::Command::new("bash").args(["-c", &script.join("\n")]).current_dir(&dir).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let left: Vec<_> = copies.iter().filter(|copy| std::fs::read_to_string(copy).unwrap() != "new").collect();
    assert!(left.is_empty(), "still the old ones: {left:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Without an adapter nobody can read another metric than those of the resources, and as long as one is missing Kubernetes takes
/// no worker away.
#[test]
fn the_autoscalers_of_the_base_look_at_what_every_cluster_measures() {
    for service in ["api", "ap", "smp", "worker"] {
        let text = read(&format!("deploy/k8s/{service}.yaml"));
        let autoscaler = text.split("\nkind: HorizontalPodAutoscaler\n").nth(1).unwrap();
        let metrics: Vec<_> = autoscaler.lines().filter_map(|l| l.strip_prefix("    - type: ")).collect();
        assert_eq!(metrics, ["Resource"], "{service}");
    }
}

/// systemd takes a comment behind a value for a part of it.
#[test]
fn no_example_of_a_setting_has_a_comment_behind_its_value() {
    let name = |s: &str| s.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    for file in [".env.example", "deploy/peppol.env"] {
        for line in read(file).lines().map(|l| l.trim_start_matches("# ")) {
            let value = line.split_once('=').filter(|(setting, _)| name(setting)).map_or("", |(_, value)| value);
            assert!(!value.contains('#'), "{file}: {line}");
        }
    }
}

/// `document-retry` opens a document of any size that `asp-api` takes, as a worker does.
#[test]
fn an_operators_command_may_take_as_much_memory_as_a_worker() {
    let limit = |file: &str| -> String {
        let text = read(&format!("deploy/k8s/{file}"));
        let line = text.lines().find(|l| l.trim_start().starts_with("limits:")).unwrap();
        line.split("memory: ").nth(1).unwrap().trim_end_matches([' ', '}']).to_string()
    };
    assert_eq!(limit("operator.yaml"), limit("worker.yaml"));
}

#[test]
fn shell_scripts_guard_host_names_and_unpacking_and_pass_python_args_via_argv() {
    let hosts = read("scripts/hosts/asp-hosts.sh");
    let known = hosts.lines().find(|l| l.starts_with("known()")).expect("known() in asp-hosts.sh");
    let guard = hosts.lines().find(|l| l.contains("partition | slow)")).expect("partition/slow guard in asp-hosts.sh");
    // Under `set -e`, `known A && known B` does not exit when A fails; `known A; known B` does, and `"a b"` must fail.
    let script = format!(
        "set -euo pipefail\nHOSTS='a b c'\n{known}\n\
         if known 'a b' 2>/dev/null; then echo SPACE_ACCEPTED; exit 1; fi\n\
         check() {{ local kind=$1; shift; {guard}; echo REACHED; }}\n\
         check partition driver 'c;id'\n"
    );
    let out = std::process::Command::new("bash").args(["-c", &script]).output().expect("run bash");
    let combined = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(!out.status.success(), "unknown first host must exit non-zero: {combined}");
    assert!(!combined.contains("SPACE_ACCEPTED") && !combined.contains("REACHED"), "{combined}");

    let bh = read("scripts/bench-hosts.sh");
    let bc = read("scripts/bench-cluster.sh");
    assert!(
        !bh.contains("latency_ms=$LATENCY_MS") && bh.contains("float(sys.argv[4])"),
        "bench-hosts parses latency as float via sys.argv"
    );
    assert!(!bc.contains("d['workers']=$w") && bc.contains("int(sys.argv[1])"), "bench-cluster uses sys.argv");

    let ov = read("scripts/official-validate.sh");
    assert!(ov.contains("[ -d \"$CACHE/$z\" ] || { echo"), "official-validate verifies directory after mv fallback");
}

#[test]
fn compose_external_images_and_ci_rust_toolchains_are_pinned() {
    let compose = read("docker-compose.yml");
    let mut external = 0;
    for line in compose.lines().map(str::trim).filter(|l| l.starts_with("image:")) {
        let img = line.trim_start_matches("image:").split_whitespace().next().unwrap_or("");
        if img.starts_with("fiscenvo-asp:") || img.starts_with("${ASP_IMAGE") {
            continue;
        }
        external += 1;
        assert!(img.contains("@sha256:"), "compose external image must be pinned by digest: {line}");
    }
    assert!(external >= 4, "checked postgres, alpine, minio and pgbouncer ({external})");

    let ci = read(".github/workflows/ci.yml");
    assert!(ci.contains("RUST_VERSION:"), "ci.yml pins stable Rust version");
    assert!(ci.contains("RUST_NIGHTLY:"), "ci.yml pins nightly Rust version");
    assert!(!ci.contains("rustup toolchain install stable"), "no unpinned stable channel in ci.yml");
    assert!(!ci.contains("rustup toolchain install nightly"), "no unpinned nightly channel in ci.yml");
    assert!(!ci.contains("--object-format=sha256"), "ci.yml must detect SHA-256 vs SHA-1 from GITHUB_SHA");
    assert!(
        ci.contains("obj_fmt=sha256") && ci.contains("obj_fmt=sha1"),
        "ci.yml handles both SHA-256 and SHA-1 repos"
    );

    let sec = read(".github/workflows/security.yml");
    assert!(!sec.contains("--object-format=sha256"), "security.yml must detect SHA-256 vs SHA-1 from GITHUB_SHA");
    assert!(
        sec.contains("obj_fmt=sha256") && sec.contains("obj_fmt=sha1"),
        "security.yml handles both SHA-256 and SHA-1 repos"
    );

    let rel = read(".github/workflows/release.yml");
    assert!(
        rel.contains("MUSL_BUILDER_IMAGE: public.ecr.aws/docker/library/rust:1.100.1-alpine@sha256:"),
        "release.yml pins musl builder by version and digest"
    );
    assert!(
        rel.lines().any(|l| l.contains("BUILDKIT_IMAGE: moby/buildkit:") && l.contains("@sha256:")),
        "release.yml pins BuildKit image by digest"
    );
    assert!(rel.contains("needs: [identity, linux, image]"), "image-publish waits for linux archive builds");
    let sign_pos = rel.find("cosign sign --yes --recursive \"${IMAGE}@${DIGEST}\"").expect("recursive digest sign");
    let verify_pos = rel.find("cosign verify \"${IMAGE}@${DIGEST}\"").expect("immutable digest verify");
    let promote_pos = rel.find("docker buildx imagetools create --prefer-index=false").expect("tag promotion");
    assert!(
        sign_pos < verify_pos && verify_pos < promote_pos,
        "sign and verify immutable digest before promoting tags"
    );
    assert!(rel.contains("obj_fmt=sha256") && rel.contains("obj_fmt=sha1"), "handles both SHA-256 and SHA-1 repos");
}

/// What the release workflow says before its jobs, and the jobs by name.
fn release_workflow() -> (String, Vec<(String, String)>) {
    let text = read(".github/workflows/release.yml");
    let (head, jobs) = text.split_once("\njobs:\n").unwrap();
    (head.to_string(), blocks(jobs, 2))
}

/// Release 2.0.0 was out seven minutes before the ci run of its tag had ended.
#[test]
fn no_job_of_a_release_publishes_before_ci_has_passed_for_its_commit() {
    let (head, jobs) = release_workflow();
    assert!(!head.contains(": write"), "a job that may publish says so itself");
    let gate = &jobs.iter().find(|(name, _)| name == "identity").unwrap().1;
    let step = gate.split("\n      - ").find(|s| s.contains("scripts/ci-passed.sh \"$GITHUB_SHA\"")).unwrap();
    assert!(step.contains("\n        if: github.event_name == 'push'\n") && !gate.contains("continue-on-error"));
    assert!(gate.contains("actions: read"), "may read the runs of ci");
    assert!(gate.find("ci-passed.sh") < gate.find("date -u"), "an image's date is that of its build, not of the wait");
    let mut publishing = vec![];
    for (name, body) in jobs.iter().filter(|(_, body)| body.contains(": write")) {
        let needs = body.lines().find_map(|l| l.strip_prefix("    needs: ")).unwrap_or_default();
        let waits = needs.trim_matches(['[', ']']).split(", ").any(|n| n == "identity");
        assert!(waits, "{name} does not wait for the gate");
        // `if: always()` and the like run a job whatever became of those that it needs, unless it asks.
        if ["always()", "failure()", "cancelled()"].iter().any(|f| body.contains(f)) {
            assert!(body.contains("needs.identity.result == 'success' &&"), "{name} runs behind a closed gate");
        }
        publishing.push(name.as_str());
    }
    assert_eq!(publishing, ["image", "image-publish", "release"]);
}

/// Started by hand (workflow_dispatch) the release workflow is a trial.
#[test]
fn a_trial_of_a_release_signs_and_publishes_nothing() {
    const TAG_ONLY: &str = "if: github.event_name == 'push'";
    let public = ["docker login", "push=true", "cosign sign", "actions/attest@", "imagetools create", "gh release"];
    let mut found = 0;
    for (name, body) in release_workflow().1 {
        let (job, steps) = body.split_once("    steps:\n").unwrap();
        for step in steps.split("\n      - ").filter(|s| public.iter().any(|p| s.contains(p))) {
            assert!(job.contains(TAG_ONLY) || step.contains(TAG_ONLY), "{name}: {step}");
            found += 1;
        }
    }
    assert!(found >= 9, "found the steps ({found})");
}

/// Whether scripts/ci-passed.sh lets a release go on, what it says and what it asked, when `gh` gives these answers one
/// after the other (the last one again and again; "!" is an error) and nobody sleeps.
fn ci_passed(answers: &str) -> (bool, String, Vec<String>) {
    let dir = std::env::temp_dir().join(format!("asp-gate-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let stub = r#"
        sleep() { :; }
        gh() {
          echo "${*//$'\n'/ }" >> "$ASKED"
          IFS='|' read -ra answers <<< "$ANSWERS|"
          n=$(wc -l < "$ASKED")
          [ "$n" -le ${#answers[@]} ] || n=${#answers[@]}
          [ "${answers[n - 1]}" != '!' ] && printf %b "${answers[n - 1]}"
        }"#;
    std::fs::write(dir.join("stub"), stub).unwrap();
    let out = std::process::Command::new("bash")
        .args([concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/ci-passed.sh"), "0123abcd"])
        .envs([("BASH_ENV", dir.join("stub")), ("ASKED", dir.join("asked"))])
        .envs([("ANSWERS", answers), ("GITHUB_REPOSITORY", "owner/name")])
        .output()
        .unwrap();
    let asked = std::fs::read_to_string(dir.join("asked")).unwrap().lines().map(String::from).collect();
    std::fs::remove_dir_all(dir).unwrap();
    (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned(), asked)
}

#[test]
fn only_a_ci_run_that_passed_lets_a_release_go_on() {
    let (passed, _, asked) = ci_passed("completed https://run/1 success");
    assert!(passed && asked.len() == 1);
    for part in ["run list -R owner/name ", " -w ci.yml ", " -e push ", " -c 0123abcd ", "sort_by(-.number)"] {
        assert!(asked[0].contains(part), "asks for this commit's runs of ci, the newest first: {}", asked[0]);
    }
    // The commit's branch and its tag have a run each: none may be open, then the newest decides.
    let going = [
        "",
        "queued https://run/2",
        "!",
        "completed https://run/2 success\\nin_progress https://run/1",
        "in_progress https://run/2\\ncompleted https://run/1 success",
        "completed https://run/2 success\\ncompleted https://run/1 failure",
    ];
    let (passed, said, asked) = ci_passed(&going.join("|"));
    assert!(passed && asked.len() == going.len(), "waits for a run to show up, for GitHub and for all runs: {said}");
    for conclusion in ["failure", "cancelled", "timed_out", "skipped"] {
        let ended = format!("completed https://run/2 {conclusion}\\ncompleted https://run/1 success");
        let (passed, said, asked) = ci_passed(&format!("in_progress https://run/2|{ended}"));
        assert!(!passed && asked.len() == 2, "{conclusion}: {said}");
        assert!(said.contains(&format!("'{conclusion}'")) && said.contains("https://run/2"), "{said}");
    }
    let (passed, said, asked) = ci_passed("");
    assert!(!passed && said.contains("There is no run") && asked.len() < 20, "{said}");
    for never in ["in_progress https://run/1", "!"] {
        let (passed, said, _) = ci_passed(never);
        assert!(!passed && said.contains("within an hour"), "{never}: {said}");
    }
}

/// The daily check of the audit log as docs/OPERATIONS.md has it, on Kubernetes with the function `asp` from there:
/// whether it went well, and which head is kept then, when the pod's log is this ("!": it cannot be read).
fn daily_check(log: &str, succeeded: &str) -> (bool, String) {
    let runbook = read("docs/OPERATIONS.md");
    let block = |with: &str| {
        let blocks = runbook.split("```sh\n").skip(1).map(|b| b.split("```").next().unwrap());
        blocks.filter(|b| b.contains(with)).map(str::to_string).next().unwrap()
    };
    let cluster = r#"
        jq() { cat > /dev/null; }
        kubectl() {
          case "$*" in
            *' create -f - '*) cat > /dev/null; echo asp-operator-x7k2p ;;
            *' logs '*) [ "$LOG" != '!' ] && printf %b "$LOG" ;;
            *.status.conditions*) echo Complete ;;
            *.status.succeeded*) printf %s "$SUCCEEDED" ;;
          esac
        }"#;
    let check = block("audit-verify \"$(cat head)\"").replace("fiscenvo-asp ", "asp ");
    let dir = std::env::temp_dir().join(format!("asp-daily-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("head"), "7:00\n").unwrap();
    let run = std::process::Command::new("bash")
        .args(["-c", &[cluster, &block("--from=cronjob/asp-operator"), &check].join("\n")])
        .envs([("LOG", log), ("SUCCEEDED", succeeded)])
        .current_dir(&dir)
        .output()
        .unwrap();
    let head = std::fs::read_to_string(dir.join("head")).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    (run.status.success(), head)
}

/// Whoever compares the next day's log with no head does not notice that its end was cut off.
#[test]
fn the_daily_check_of_the_audit_log_never_loses_the_head_that_was_kept() {
    let kept = |head: &str| format!("{head}\n");
    assert_eq!(
        daily_check("8 entries, every one there and as it was written\\nhead 8:ab\\n", "1"),
        (true, kept("8:ab"))
    );
    for (what, log, succeeded) in [
        ("something was found", "removed: entry 3 (id 3)\\nhead 8:ab\\n", ""),
        ("the log of the pod cannot be read", "!", "1"),
        ("it is empty", "", "1"),
    ] {
        assert_eq!(daily_check(log, succeeded), (false, kept("7:00")), "{what}");
    }
}

#[test]
fn a_release_is_signed_attested_and_verified_before_it_is_public() {
    let (_, jobs) = release_workflow();
    let still = "test \"$(gh api \"repos/$GITHUB_REPOSITORY/commits/$GITHUB_REF\" --jq .sha)\" = \"$GITHUB_SHA\"";
    let image = [
        "cosign sign ",
        "uses: actions/attest@",
        "cosign verify ",
        "gh attestation verify ",
        still,
        "-t \"$IMAGE:$VERSION\"",
    ];
    let files =
        ["sign-blob ", "verify-blob ", "uses: actions/attest@", "gh attestation verify ", still, "gh release create "];
    let gate = ["scripts/ci-passed.sh ", still];
    for (job, steps) in [("identity", &gate[..]), ("image-publish", &image[..]), ("release", &files[..])] {
        let body = &jobs.iter().find(|(name, _)| name == job).unwrap().1;
        let at: Vec<_> = steps.iter().map(|s| body.find(s).unwrap_or_else(|| panic!("{job}: no {s}"))).collect();
        assert!(at.is_sorted(), "{job}: {steps:?} in this order, not {at:?}");
    }
}

/// The licences of the crates ask that their notices go into every copy.
#[test]
fn every_archive_and_image_has_the_licences_and_its_programs_name_their_crates() {
    let (release, dockerfile) = (read(".github/workflows/release.yml"), read("Dockerfile"));
    assert!(release.contains("cp LICENSE THIRD-PARTY-LICENSES "), "the archives");
    // The guides have their reader take these from there, as root.
    for part in [" docker-compose.yml \"dist/", "cp -r deploy docs \"dist/", "tar -C dist --owner=0 --group=0 "] {
        assert!(release.contains(part), "{part}");
    }
    assert!(dockerfile.contains("COPY LICENSE THIRD-PARTY-LICENSES /usr/share/doc/fiscenvo-asp/"), "the image");
    for text in [&release, &dockerfile] {
        assert!(text.contains("cargo auditable build --release --locked"), "the programs name their crates");
    }
    assert_eq!(release.matches("scripts/sbom.sh ").count(), 2, "a list of what is in the archives and in the image");
    assert!(read(".github/workflows/ci.yml").contains("scripts/licenses.sh --check"), "CI notices an outdated file");
    let texts = read("THIRD-PARTY-LICENSES");
    for file in ["third_party/einvoice-xdm/LICENSES/MIT.txt", "third_party/toolchain.txt", "third_party/ubl.txt"] {
        assert!(texts.contains(&read(file)), "{file}");
    }
    let of_its_tables = |t: &str| t.starts_with("\nregex-syntax ") && t.contains("UNICODE, INC. LICENSE AGREEMENT");
    assert!(texts.split(&"=".repeat(80)).any(of_its_tables), "what a crate carries has terms of its own");
}

#[test]
fn ci_tests_the_oldest_postgresql_that_is_promised_the_upgrade_and_what_is_released() {
    assert!(read("docs/INSTALL.md").contains("PostgreSQL 16+") && read("docker-compose.yml").contains("/postgres:18-"));
    let ci = read(".github/workflows/ci.yml");
    assert!(ci.contains("postgres: [18, 16]") && ci.contains("TEST_POSTGRES: ${{ matrix.postgres }}"));
    assert!(read("scripts/test.sh").contains("postgres:${TEST_POSTGRES:-18}-alpine"));
    assert!(ci.contains("run: scripts/upgrade-test.sh"), "from the last release and back");
    let nightly = ci.split("\n      - ").find(|s| s.contains("gh release view") && s.contains("cargo audit --file"));
    let when = "if: github.event_name == 'schedule' && !cancelled()";
    assert!(nightly.unwrap().contains(when), "advisories for the newest release, whatever they say of this commit");
}

#[test]
fn systemd_scaled_units_isolate_users_and_install_docs_never_source_env_through_sh() {
    for (unit, user, env, ops_addr) in [
        ("deploy/systemd/fiscenvo-asp.service", "fiscenvo-asp", "/etc/fiscenvo-asp/asp.env", None),
        ("deploy/systemd/asp-api.service", "asp-api", "/etc/fiscenvo-asp/api.env", Some("127.0.0.1:9091")),
        ("deploy/systemd/asp-ap.service", "asp-ap", "/etc/fiscenvo-asp/ap.env", Some("127.0.0.1:9092")),
        ("deploy/systemd/asp-smp.service", "asp-smp", "/etc/fiscenvo-asp/smp.env", Some("127.0.0.1:9093")),
        ("deploy/systemd/asp-worker.service", "asp-worker", "/etc/fiscenvo-asp/worker.env", Some("127.0.0.1:9094")),
    ] {
        let text = read(unit);
        assert!(text.contains(&format!("User={user}\n")), "{unit}: User={user}");
        assert!(text.contains(&format!("Group={user}\n")), "{unit}: Group={user}");
        assert!(text.contains(&format!("EnvironmentFile={env}\n")), "{unit}: EnvironmentFile={env}");
        // A host that is shut down stops them the other way round, and the service still has to write.
        assert!(text.contains("\nAfter=network-online.target postgresql.service "), "{unit} before its database");
        if let Some(addr) = ops_addr {
            assert!(
                text.contains(&format!("Environment=OPS_ADDR={addr}\n")),
                "{unit}: distinct default OPS_ADDR={addr}"
            );
        }
    }
    for doc in ["docs/INSTALL.md", "deploy/systemd/INSTALL.txt"] {
        let text = read(doc);
        assert!(!text.contains(". /etc/fiscenvo-asp/asp.env"), "{doc}: must not source env file via sh");
        assert!(text.contains("systemd-run --pipe --wait"), "{doc}: migrate uses systemd-run EnvironmentFile");
    }
    let kustomize = read("deploy/k8s/kustomization.yaml");
    assert!(kustomize.contains("newTag: \"2.2.1\""), "kustomization.yaml matches the published tag");
}
