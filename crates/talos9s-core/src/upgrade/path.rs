//! Talos upgrade paths and the Kubernetes versions each Talos minor supports
//!
//! The table is copied from Sidero's support matrix and updated in the
//! talos9s release that follows a Talos minor. A minor outside it is
//! unknown, never guessed: the plan says to update talos9s.

use std::fmt;

/// A Talos or Kubernetes release version, `vX.Y.Z` with an optional
/// pre-release suffix (`v1.14.0-beta.1`)
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    /// Pre-release suffix without the dash; sorts below the release only
    /// loosely (string order), which is enough to refuse downgrades
    pub pre: Option<String>,
}

impl Version {
    /// `v1.14.6`, `1.14.6`, `v1.14.0-beta.1`; `None` for anything else
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim().trim_start_matches('v');
        let (core, pre) = match text.split_once('-') {
            Some((core, pre)) => (core, Some(pre.to_string())),
            None => (text, None),
        };
        let mut parts = core.split('.');
        let mut next = || parts.next()?.parse::<u64>().ok();
        let (major, minor, patch) = (next()?, next()?, next()?);
        parts.next().is_none().then_some(Version {
            major,
            minor,
            patch,
            pre,
        })
    }

    pub fn minor_pair(&self) -> (u64, u64) {
        (self.major, self.minor)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{}.{}.{}", self.major, self.minor, self.patch)?;
        if let Some(pre) = &self.pre {
            write!(f, "-{pre}")?;
        }
        Ok(())
    }
}

/// What one Talos minor supports
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Support {
    /// The Talos minor, e.g. `(1, 14)`
    pub talos: (u64, u64),
    /// Minors a node may upgrade from (besides patches of this one)
    pub upgrades_from: &'static [(u64, u64)],
    /// Oldest and newest supported Kubernetes minor
    pub kubernetes: ((u64, u64), (u64, u64)),
}

/// Talos minors talos9s knows, oldest first. Verify against the support
/// matrix in the Talos docs when adding a row.
pub const SUPPORT: &[Support] = &[
    Support {
        talos: (1, 11),
        upgrades_from: &[(1, 10)],
        kubernetes: ((1, 29), (1, 34)),
    },
    Support {
        talos: (1, 12),
        upgrades_from: &[(1, 11)],
        kubernetes: ((1, 30), (1, 35)),
    },
    Support {
        talos: (1, 13),
        upgrades_from: &[(1, 12)],
        kubernetes: ((1, 31), (1, 36)),
    },
    Support {
        talos: (1, 14),
        upgrades_from: &[(1, 13)],
        kubernetes: ((1, 32), (1, 37)),
    },
];

/// The oldest Talos minor talos9s upgrades from: older nodes have only the
/// deprecated `MachineService.Upgrade`
pub const OLDEST_RUNNING: (u64, u64) = (1, 13);

/// The table's row for a Talos minor
pub fn support(minor: (u64, u64)) -> Option<&'static Support> {
    SUPPORT.iter().find(|s| s.talos == minor)
}

/// The newest Talos minor in the table, for "update talos9s" messages
pub fn newest_known() -> (u64, u64) {
    SUPPORT.last().map_or((0, 0), |s| s.talos)
}

/// Whether a path holds, and why not
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathCheck {
    /// Already on the target: the node is skipped
    Current,
    Ok,
    Refused(String),
    Unknown(String),
}

fn minor_text((major, minor): (u64, u64)) -> String {
    format!("{major}.{minor}")
}

/// Whether a node on `running` can upgrade to `target` in one step
pub fn upgrade_path(running: &Version, target: &Version) -> PathCheck {
    if running == target {
        return PathCheck::Current;
    }
    if target < running {
        return PathCheck::Refused(format!("{target} is older than the running {running}"));
    }
    if running.minor_pair() < OLDEST_RUNNING {
        return PathCheck::Refused(format!(
            "{running} is older than {}: upgrade it with talosctl first",
            minor_text(OLDEST_RUNNING)
        ));
    }
    let Some(row) = support(target.minor_pair()) else {
        return PathCheck::Unknown(format!(
            "talos9s knows Talos up to {}: update talos9s",
            minor_text(newest_known())
        ));
    };
    if running.minor_pair() == target.minor_pair()
        || row.upgrades_from.contains(&running.minor_pair())
    {
        return PathCheck::Ok;
    }
    if running.major != target.major {
        return PathCheck::Refused(format!("{running} to {target} changes the major version"));
    }
    PathCheck::Refused(format!(
        "{} upgrades only from {}: go through each minor",
        minor_text(target.minor_pair()),
        row.upgrades_from
            .iter()
            .map(|&m| minor_text(m))
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// Whether Talos `target` runs Kubernetes `kubernetes`
pub fn kubernetes_supported(target: &Version, kubernetes: &Version) -> PathCheck {
    let Some(row) = support(target.minor_pair()) else {
        return PathCheck::Unknown(format!(
            "talos9s knows Talos up to {}: update talos9s",
            minor_text(newest_known())
        ));
    };
    let (oldest, newest) = row.kubernetes;
    let k = kubernetes.minor_pair();
    if (oldest..=newest).contains(&k) {
        PathCheck::Ok
    } else {
        PathCheck::Refused(format!(
            "Talos {} supports Kubernetes {} to {}, the cluster runs {kubernetes}",
            minor_text(target.minor_pair()),
            minor_text(oldest),
            minor_text(newest)
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    #[test]
    fn parses_versions() {
        assert_eq!(v("v1.14.6").minor_pair(), (1, 14));
        assert_eq!(v("1.14.6").patch, 6);
        assert_eq!(v("v1.14.0-beta.1").pre.as_deref(), Some("beta.1"));
        assert_eq!(v("v1.14.0-beta.1").to_string(), "v1.14.0-beta.1");
        assert!(Version::parse("v1.14").is_none());
        assert!(Version::parse("latest").is_none());
        assert!(Version::parse("v1.14.6.1").is_none());
    }

    /// The rows, so a change to the table shows in review
    #[test]
    fn support_table_rows() {
        let rows: Vec<String> = SUPPORT
            .iter()
            .map(|s| {
                format!(
                    "{} from {:?} k8s {}-{}",
                    minor_text(s.talos),
                    s.upgrades_from,
                    minor_text(s.kubernetes.0),
                    minor_text(s.kubernetes.1)
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                "1.11 from [(1, 10)] k8s 1.29-1.34",
                "1.12 from [(1, 11)] k8s 1.30-1.35",
                "1.13 from [(1, 12)] k8s 1.31-1.36",
                "1.14 from [(1, 13)] k8s 1.32-1.37",
            ]
        );
        // Oldest first: newest_known relies on it
        assert!(SUPPORT.windows(2).all(|w| w[0].talos < w[1].talos));
    }

    #[test]
    fn upgrade_paths() {
        assert_eq!(
            upgrade_path(&v("v1.14.6"), &v("v1.14.6")),
            PathCheck::Current
        );
        assert_eq!(upgrade_path(&v("v1.14.2"), &v("v1.14.6")), PathCheck::Ok);
        assert_eq!(upgrade_path(&v("v1.13.4"), &v("v1.14.6")), PathCheck::Ok);
        assert!(matches!(
            upgrade_path(&v("v1.14.6"), &v("v1.14.2")),
            PathCheck::Refused(r) if r.contains("older")
        ));
        assert!(matches!(
            upgrade_path(&v("v1.12.9"), &v("v1.14.6")),
            PathCheck::Refused(r) if r.contains("older than 1.13")
        ));
        assert!(matches!(
            upgrade_path(&v("v1.13.4"), &v("v1.15.0")),
            PathCheck::Unknown(r) if r.contains("update talos9s")
        ));
    }

    #[test]
    fn kubernetes_support() {
        assert_eq!(
            kubernetes_supported(&v("v1.14.6"), &v("v1.34.2")),
            PathCheck::Ok
        );
        assert!(matches!(
            kubernetes_supported(&v("v1.14.6"), &v("v1.31.0")),
            PathCheck::Refused(r) if r.contains("1.32 to 1.37")
        ));
        assert!(matches!(
            kubernetes_supported(&v("v2.0.0"), &v("v1.34.2")),
            PathCheck::Unknown(_)
        ));
    }
}
