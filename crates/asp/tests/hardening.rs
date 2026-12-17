//! Container hardening, checked on what is committed (CIS Docker Benchmark 4.1/5.3/5.12/5.25, Kubernetes Pod
//! Security Standard "restricted"): the image runs as a non-root user from a distroless base without a shell;
//! every container of ours in docker-compose.yml runs read-only, without capabilities and without privilege
//! escalation; every Kubernetes workload is non-root, read-only, drops all capabilities, uses the runtime's
//! seccomp profile and mounts no service account token. `scripts/check-image.sh` checks the built image itself.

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
    let anchor_text =
        |name: &str| anchors.iter().find(|(k, _)| k.contains(name)).map(|(_, v)| v.clone()).unwrap_or_default();
    let mut ours = 0;
    for (name, body) in blocks(services, 2) {
        if name == "volumes" {
            continue;
        }
        // Anchored settings count as the service's own.
        let mut text = body.clone();
        for a in ["*asp-prod", "*asp"] {
            if body.contains(&format!("<<: {a}")) {
                text.push_str(&anchor_text(&format!("&{}", &a[1..])));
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
    assert_eq!(prod.len(), 5, "migrate, api, ap, smp, worker");
    for (name, body) in prod {
        let own = name.trim_start_matches("prod-");
        assert!(body.contains(&format!("ASP_SECRETS_DIR}}/{own}.env\"")), "{name}: its own secret values");
        assert!(
            body.contains(&format!("ASP_SECRETS_DIR}}/{own}\", target: /run/secrets/asp")),
            "{name}: its own files"
        );
        assert_eq!(body.matches("ASP_SECRETS_DIR}/").count(), 2, "{name}: no other service's secrets");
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
            if !doc
                .lines()
                .any(|l| matches!(l, "kind: Deployment" | "kind: Job" | "kind: StatefulSet" | "kind: DaemonSet"))
            {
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
        }
    }
    assert!(workloads >= 5, "found the workloads ({workloads})");
}
