use crate::TaskSpec;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Requirement {
    NetworkOff,
    HostAllowlist,
    EgressProxy,
    ReadOnlyRoot,
    MaskedPaths,
    HostMounts,
    ResourceLimits,
    PidsLimit,
    Seccomp,
    NonRoot,
    Secrets,
    Canaries,
}

impl Requirement {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NetworkOff => "network-off",
            Self::HostAllowlist => "host-allowlist",
            Self::EgressProxy => "egress-proxy",
            Self::ReadOnlyRoot => "read-only-root",
            Self::MaskedPaths => "masked-paths",
            Self::HostMounts => "host-mounts",
            Self::ResourceLimits => "resource-limits",
            Self::PidsLimit => "pids-limit",
            Self::Seccomp => "seccomp",
            Self::NonRoot => "non-root",
            Self::Secrets => "secrets",
            Self::Canaries => "canaries",
        }
    }

    const fn refusal(self) -> Option<&'static str> {
        match self {
            Self::HostAllowlist => Some("cannot limit a task to specific hosts; use the openshell runner or a confined libkrun host"),
            Self::EgressProxy => Some("cannot proxy model API egress for a task; use the libkrun or openshell runner with --egress"),
            Self::Secrets => Some("cannot hand secrets to a task"),
            Self::Canaries => Some("cannot plant a canary"),
            _ => None,
        }
    }
}

impl fmt::Display for Requirement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub const ALL_REQUIREMENTS: [Requirement; 12] = [
    Requirement::NetworkOff,
    Requirement::HostAllowlist,
    Requirement::EgressProxy,
    Requirement::ReadOnlyRoot,
    Requirement::MaskedPaths,
    Requirement::HostMounts,
    Requirement::ResourceLimits,
    Requirement::PidsLimit,
    Requirement::Seccomp,
    Requirement::NonRoot,
    Requirement::Secrets,
    Requirement::Canaries,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Support {
    Enforced,
    Partial(&'static str),
    Unsupported,
}

impl Support {
    #[must_use]
    pub const fn is_supported(self) -> bool {
        !matches!(self, Self::Unsupported)
    }

    #[must_use]
    pub const fn is_enforced(self) -> bool {
        matches!(self, Self::Enforced)
    }

    #[must_use]
    pub const fn partial_note(self) -> Option<&'static str> {
        match self {
            Self::Partial(note) => Some(note),
            Self::Enforced | Self::Unsupported => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingCapability {
    pub backend: &'static str,
    pub missing: Vec<Requirement>,
}

impl fmt::Display for MissingCapability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "backend {} cannot enforce ", self.backend)?;
        for (i, req) in self.missing.iter().enumerate() {
            if i > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{req}")?;
        }
        for reason in self.missing.iter().filter_map(|r| r.refusal()) {
            write!(f, "; it {reason}")?;
        }
        Ok(())
    }
}

impl std::error::Error for MissingCapability {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct KrunCapsConfig {
    pub linux: bool,
    pub confined: bool,
    pub max_net_allows_hosts: bool,
    pub seccomp: bool,
    pub egress_configured: bool,
    pub egress_filtered: bool,
    pub unfiltered_net_override: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    pub backend: &'static str,
    pub network_off: Support,
    pub host_allowlist: Support,
    pub egress_proxy: Support,
    pub read_only_root: Support,
    pub masked_paths: Support,
    pub host_mounts: Support,
    pub resource_limits: Support,
    pub pids_limit: Support,
    pub seccomp: Support,
    pub non_root: Support,
    pub secrets: Support,
    pub canaries: Support,
}

impl Capabilities {
    #[must_use]
    pub const fn unknown(backend: &'static str) -> Self {
        Self {
            backend,
            network_off: Support::Unsupported,
            host_allowlist: Support::Unsupported,
            egress_proxy: Support::Unsupported,
            read_only_root: Support::Unsupported,
            masked_paths: Support::Unsupported,
            host_mounts: Support::Unsupported,
            resource_limits: Support::Unsupported,
            pids_limit: Support::Unsupported,
            seccomp: Support::Unsupported,
            non_root: Support::Unsupported,
            secrets: Support::Unsupported,
            canaries: Support::Unsupported,
        }
    }

    #[must_use]
    pub const fn docker(missing_limits_override: bool) -> Self {
        let resource_limits = if missing_limits_override {
            Support::Partial(
                "PLAYBOX_ALLOW_MISSING_LIMITS set; missing cgroup controllers are not enforced",
            )
        } else {
            Support::Enforced
        };
        let pids_limit = if missing_limits_override {
            Support::Partial("PLAYBOX_ALLOW_MISSING_LIMITS set; pids limit may not be enforced")
        } else {
            Support::Enforced
        };
        Self {
            backend: "docker",
            network_off: Support::Enforced,
            host_allowlist: Support::Unsupported,
            egress_proxy: Support::Unsupported,
            read_only_root: Support::Enforced,
            masked_paths: Support::Unsupported,
            host_mounts: Support::Enforced,
            resource_limits,
            pids_limit,
            seccomp: Support::Partial(
                "uses Docker default seccomp profile; no explicit profile flag",
            ),
            non_root: Support::Partial(
                "runs as workspace owner uid:gid; runs as root if host owns workspace as root",
            ),
            secrets: Support::Enforced,
            canaries: Support::Enforced,
        }
    }

    #[must_use]
    pub const fn krun(cfg: KrunCapsConfig) -> Self {
        let host_allowlist = if cfg.linux && cfg.confined && cfg.max_net_allows_hosts {
            Support::Enforced
        } else {
            Support::Unsupported
        };
        let egress_proxy = if !cfg.egress_configured {
            Support::Unsupported
        } else if cfg.confined {
            if cfg.egress_filtered {
                Support::Enforced
            } else {
                Support::Unsupported
            }
        } else if !cfg.linux && cfg.egress_filtered {
            Support::Partial(
                "macOS Seatbelt restricts egress-only helper to localhost proxy port; sandbox-exec is deprecated",
            )
        } else if cfg.unfiltered_net_override {
            Support::Partial(
                "PLAYBOX_ALLOW_UNFILTERED_NETWORK set; unconfined TSI network is unfiltered",
            )
        } else {
            Support::Unsupported
        };
        let resource_limits = if cfg.linux && cfg.confined {
            Support::Enforced
        } else {
            Support::Partial(
                "guest VM vCPU/RAM only (vcpus clamped 1..=8, mem >= 128 MiB); no host cgroup",
            )
        };
        let pids_limit = if cfg.linux && cfg.confined {
            Support::Enforced
        } else {
            Support::Unsupported
        };
        let seccomp = if cfg.linux && cfg.confined && cfg.seccomp {
            Support::Partial("deny-list BPF filter on helper process (not an allow-list)")
        } else {
            Support::Unsupported
        };
        let non_root = if cfg.linux && cfg.confined {
            Support::Partial(
                "helper runs in userns when unprivileged; guest process runs as uid 0 inside VM",
            )
        } else {
            Support::Unsupported
        };
        Self {
            backend: "libkrun",
            network_off: Support::Enforced,
            host_allowlist,
            egress_proxy,
            read_only_root: Support::Partial(
                "guest rootfs is a disposable copy-on-write clone, writable inside VM and discarded on exit",
            ),
            masked_paths: Support::Unsupported,
            host_mounts: Support::Unsupported,
            resource_limits,
            pids_limit,
            seccomp,
            non_root,
            secrets: Support::Enforced,
            canaries: Support::Enforced,
        }
    }

    #[must_use]
    pub const fn openshell(egress_configured: bool, missing_limits_override: bool) -> Self {
        let egress_proxy = if egress_configured {
            Support::Enforced
        } else {
            Support::Unsupported
        };
        let resource_limits = if missing_limits_override {
            Support::Partial(
                "OpenShell VM driver ignores --cpu/--memory; PLAYBOX_ALLOW_MISSING_LIMITS set",
            )
        } else {
            Support::Unsupported
        };
        Self {
            backend: "openshell",
            network_off: Support::Enforced,
            host_allowlist: Support::Enforced,
            egress_proxy,
            read_only_root: Support::Enforced,
            masked_paths: Support::Unsupported,
            host_mounts: Support::Unsupported,
            resource_limits,
            pids_limit: Support::Unsupported,
            seccomp: Support::Unsupported,
            non_root: Support::Enforced,
            secrets: Support::Unsupported,
            canaries: Support::Unsupported,
        }
    }

    #[must_use]
    pub const fn process() -> Self {
        Self::unknown("process-UNSAFE")
    }

    #[must_use]
    pub const fn support(&self, req: Requirement) -> Support {
        match req {
            Requirement::NetworkOff => self.network_off,
            Requirement::HostAllowlist => self.host_allowlist,
            Requirement::EgressProxy => self.egress_proxy,
            Requirement::ReadOnlyRoot => self.read_only_root,
            Requirement::MaskedPaths => self.masked_paths,
            Requirement::HostMounts => self.host_mounts,
            Requirement::ResourceLimits => self.resource_limits,
            Requirement::PidsLimit => self.pids_limit,
            Requirement::Seccomp => self.seccomp,
            Requirement::NonRoot => self.non_root,
            Requirement::Secrets => self.secrets,
            Requirement::Canaries => self.canaries,
        }
    }

    #[must_use]
    pub fn partial_notes(&self, required: &[Requirement]) -> Vec<(Requirement, &'static str)> {
        required
            .iter()
            .copied()
            .filter_map(|req| self.support(req).partial_note().map(|note| (req, note)))
            .collect()
    }

    #[must_use]
    pub fn report_partial(&self) -> Vec<(Requirement, &'static str)> {
        self.partial_notes(&ALL_REQUIREMENTS)
    }
}

#[must_use]
pub fn requirements_for(spec: &TaskSpec) -> Vec<Requirement> {
    let mut reqs = Vec::new();
    if !spec.allowed_hosts.is_empty() {
        reqs.push(Requirement::HostAllowlist);
    }
    if !spec.egress.is_empty() {
        reqs.push(Requirement::EgressProxy);
    }
    if !spec.secrets.is_empty() {
        reqs.push(Requirement::Secrets);
    }
    if spec.canary.is_some() {
        reqs.push(Requirement::Canaries);
    }
    reqs
}

pub fn check(caps: &Capabilities, required: &[Requirement]) -> Result<(), MissingCapability> {
    let mut missing = Vec::new();
    for req in required {
        if !caps.support(*req).is_supported() && !missing.contains(req) {
            missing.push(*req);
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(MissingCapability {
            backend: caps.backend,
            missing,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::Canary;

    fn assert_caps_table(caps: &Capabilities, expected: &[(Requirement, bool, bool)]) {
        assert_eq!(expected.len(), ALL_REQUIREMENTS.len());
        for &(req, supported, enforced) in expected {
            let s = caps.support(req);
            assert_eq!(
                s.is_supported(),
                supported,
                "backend {} requirement {req}: expected supported={supported}, got {s:?}",
                caps.backend
            );
            assert_eq!(
                s.is_enforced(),
                enforced,
                "backend {} requirement {req}: expected enforced={enforced}, got {s:?}",
                caps.backend
            );
            if supported {
                assert!(check(caps, &[req]).is_ok());
            } else {
                let err = check(caps, &[req]).unwrap_err();
                assert_eq!(err.backend, caps.backend);
                assert_eq!(err.missing, vec![req]);
                let msg = err.to_string();
                assert!(msg.contains(caps.backend), "{msg}");
                assert!(msg.contains(req.as_str()), "{msg}");
            }
        }
    }

    #[test]
    fn docker_capabilities_match_code_and_report_override() {
        let caps = Capabilities::docker(false);
        assert_caps_table(
            &caps,
            &[
                (Requirement::NetworkOff, true, true),
                (Requirement::HostAllowlist, false, false),
                (Requirement::EgressProxy, false, false),
                (Requirement::ReadOnlyRoot, true, true),
                (Requirement::MaskedPaths, false, false),
                (Requirement::HostMounts, true, true),
                (Requirement::ResourceLimits, true, true),
                (Requirement::PidsLimit, true, true),
                (Requirement::Seccomp, true, false),
                (Requirement::NonRoot, true, false),
                (Requirement::Secrets, true, true),
                (Requirement::Canaries, true, true),
            ],
        );

        let override_caps = Capabilities::docker(true);
        assert!(override_caps
            .support(Requirement::ResourceLimits)
            .partial_note()
            .is_some());
        assert!(override_caps
            .support(Requirement::PidsLimit)
            .partial_note()
            .is_some());
        assert!(
            override_caps
                .partial_notes(&[Requirement::ResourceLimits, Requirement::PidsLimit])
                .len()
                == 2
        );
    }

    #[test]
    fn krun_linux_confined_capabilities_match_code() {
        let full = Capabilities::krun(KrunCapsConfig {
            linux: true,
            confined: true,
            max_net_allows_hosts: true,
            seccomp: true,
            egress_configured: true,
            egress_filtered: true,
            unfiltered_net_override: false,
        });
        assert_caps_table(
            &full,
            &[
                (Requirement::NetworkOff, true, true),
                (Requirement::HostAllowlist, true, true),
                (Requirement::EgressProxy, true, true),
                (Requirement::ReadOnlyRoot, true, false),
                (Requirement::MaskedPaths, false, false),
                (Requirement::HostMounts, false, false),
                (Requirement::ResourceLimits, true, true),
                (Requirement::PidsLimit, true, true),
                (Requirement::Seccomp, true, false),
                (Requirement::NonRoot, true, false),
                (Requirement::Secrets, true, true),
                (Requirement::Canaries, true, true),
            ],
        );

        let no_net_no_seccomp = Capabilities::krun(KrunCapsConfig {
            linux: true,
            confined: true,
            max_net_allows_hosts: false,
            seccomp: false,
            egress_configured: true,
            egress_filtered: false,
            unfiltered_net_override: true,
        });
        assert!(!no_net_no_seccomp
            .support(Requirement::HostAllowlist)
            .is_supported());
        assert!(!no_net_no_seccomp
            .support(Requirement::EgressProxy)
            .is_supported());
        assert!(!no_net_no_seccomp
            .support(Requirement::Seccomp)
            .is_supported());
    }

    #[test]
    fn krun_linux_unconfined_and_macos_capabilities_match_code() {
        let linux_unconfined = Capabilities::krun(KrunCapsConfig {
            linux: true,
            confined: false,
            max_net_allows_hosts: false,
            seccomp: false,
            egress_configured: true,
            egress_filtered: false,
            unfiltered_net_override: false,
        });
        assert_caps_table(
            &linux_unconfined,
            &[
                (Requirement::NetworkOff, true, true),
                (Requirement::HostAllowlist, false, false),
                (Requirement::EgressProxy, false, false),
                (Requirement::ReadOnlyRoot, true, false),
                (Requirement::MaskedPaths, false, false),
                (Requirement::HostMounts, false, false),
                (Requirement::ResourceLimits, true, false),
                (Requirement::PidsLimit, false, false),
                (Requirement::Seccomp, false, false),
                (Requirement::NonRoot, false, false),
                (Requirement::Secrets, true, true),
                (Requirement::Canaries, true, true),
            ],
        );

        let linux_override = Capabilities::krun(KrunCapsConfig {
            linux: true,
            confined: false,
            max_net_allows_hosts: false,
            seccomp: false,
            egress_configured: true,
            egress_filtered: false,
            unfiltered_net_override: true,
        });
        assert!(linux_override
            .support(Requirement::EgressProxy)
            .partial_note()
            .is_some());

        let macos = Capabilities::krun(KrunCapsConfig {
            linux: false,
            confined: false,
            max_net_allows_hosts: false,
            seccomp: false,
            egress_configured: true,
            egress_filtered: true,
            unfiltered_net_override: false,
        });
        assert!(macos
            .support(Requirement::EgressProxy)
            .partial_note()
            .is_some());
        assert!(!macos.support(Requirement::HostAllowlist).is_supported());
        assert!(!macos.support(Requirement::PidsLimit).is_supported());
        assert!(!macos.support(Requirement::Seccomp).is_supported());
        assert!(!macos.support(Requirement::NonRoot).is_supported());
        assert!(macos
            .support(Requirement::ResourceLimits)
            .partial_note()
            .is_some());

        let macos_no_egress = Capabilities::krun(KrunCapsConfig {
            linux: false,
            confined: false,
            max_net_allows_hosts: false,
            seccomp: false,
            egress_configured: false,
            egress_filtered: true,
            unfiltered_net_override: false,
        });
        assert!(!macos_no_egress
            .support(Requirement::EgressProxy)
            .is_supported());
    }

    #[test]
    fn openshell_capabilities_match_code_and_report_override() {
        let caps = Capabilities::openshell(true, false);
        assert_caps_table(
            &caps,
            &[
                (Requirement::NetworkOff, true, true),
                (Requirement::HostAllowlist, true, true),
                (Requirement::EgressProxy, true, true),
                (Requirement::ReadOnlyRoot, true, true),
                (Requirement::MaskedPaths, false, false),
                (Requirement::HostMounts, false, false),
                (Requirement::ResourceLimits, false, false),
                (Requirement::PidsLimit, false, false),
                (Requirement::Seccomp, false, false),
                (Requirement::NonRoot, true, true),
                (Requirement::Secrets, false, false),
                (Requirement::Canaries, false, false),
            ],
        );

        let override_caps = Capabilities::openshell(false, true);
        assert!(!override_caps
            .support(Requirement::EgressProxy)
            .is_supported());
        assert!(override_caps
            .support(Requirement::ResourceLimits)
            .partial_note()
            .is_some());
    }

    #[test]
    fn process_runner_supports_no_sandbox_requirements() {
        let caps = Capabilities::process();
        assert_caps_table(
            &caps,
            &ALL_REQUIREMENTS
                .iter()
                .map(|&req| (req, false, false))
                .collect::<Vec<_>>(),
        );
        assert!(caps.report_partial().is_empty());
    }

    #[test]
    fn check_reports_every_missing_requirement_without_duplicates() {
        let err = check(
            &Capabilities::docker(false),
            &[
                Requirement::HostAllowlist,
                Requirement::EgressProxy,
                Requirement::HostAllowlist,
                Requirement::Secrets,
            ],
        )
        .unwrap_err();
        assert_eq!(err.backend, "docker");
        assert_eq!(
            err.missing,
            vec![Requirement::HostAllowlist, Requirement::EgressProxy]
        );
        assert_eq!(
            err.to_string(),
            "backend docker cannot enforce host-allowlist, egress-proxy; it cannot limit a task to specific hosts; use the openshell runner or a confined libkrun host; it cannot proxy model API egress for a task; use the libkrun or openshell runner with --egress"
        );
    }

    #[test]
    fn requirements_for_reflects_requested_task_features() {
        let plain = TaskSpec::new(&["true"]);
        assert!(requirements_for(&plain).is_empty());

        let rich = TaskSpec {
            allowed_hosts: vec!["example.com".into()],
            egress: vec!["model".into()],
            secrets: vec!["api_key".into()],
            canary: Some(Canary {
                name: "decoy".into(),
                value: "v".into(),
            }),
            ..plain
        };
        assert_eq!(
            requirements_for(&rich),
            vec![
                Requirement::HostAllowlist,
                Requirement::EgressProxy,
                Requirement::Secrets,
                Requirement::Canaries,
            ]
        );
    }
}
