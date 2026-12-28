//! `reason-network desktop`, on Windows: a window over the local daemon's directory. It takes no messages and registers
//! no agent.

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{run, start};

#[cfg(any(test, windows))]
mod model {
    use crate::proto::{Directory, SessionInfo};

    pub fn is_local(session: &SessionInfo, directory: &Directory) -> bool {
        session.person == directory.person && session.machine == directory.machine
    }

    pub fn visible_sessions<'a>(
        directory: &'a Directory,
        query: &str,
        working: bool,
        unread: bool,
    ) -> Vec<&'a SessionInfo> {
        let query = query.trim().to_lowercase();
        directory
            .sessions
            .iter()
            .filter(|s| {
                (!working || s.status == "busy")
                    && (!unread || (is_local(s, directory) && s.unread > 0))
                    && (query.is_empty()
                        || [
                            s.address.as_str(),
                            &s.name,
                            &s.person,
                            &s.machine,
                            &s.agent,
                            &s.cwd,
                            s.repo.as_deref().unwrap_or_default(),
                            s.branch.as_deref().unwrap_or_default(),
                            s.doing.as_deref().unwrap_or_default(),
                        ]
                        .iter()
                        .any(|field| field.to_lowercase().contains(&query)))
            })
            .collect()
    }

    #[cfg(test)]
    pub mod tests {
        use super::*;
        use crate::proto::Tier;

        pub fn directory() -> Directory {
            let local = SessionInfo {
                address: "alice/项目-codex".into(),
                name: "项目".into(),
                person: "alice".into(),
                machine: "pc".into(),
                agent: "codex".into(),
                cwd: "C:\\项目 空格".into(),
                repo: Some("REASON".into()),
                branch: Some("feat/desktop".into()),
                status: "busy".into(),
                since: None,
                doing: Some("Review Unicode".into()),
                tier: Tier::Pull,
                unread: 3,
                is_me: false,
                reason_session: None,
            };
            let mut remote = local.clone();
            remote.address = "alice/remote".into();
            remote.machine = "laptop".into();
            remote.status = "idle".into();
            let mut other = local.clone();
            other.address = "bob/codex".into();
            other.person = "bob".into();
            Directory {
                config_warning: None,
                team: Some("test".into()),
                person: "alice".into(),
                machine: "pc".into(),
                machines: vec![],
                sessions: vec![local, remote, other],
            }
        }

        #[test]
        fn unread_is_local_to_both_person_and_machine() {
            let d = directory();
            assert!(is_local(&d.sessions[0], &d));
            assert!(!is_local(&d.sessions[1], &d));
            assert!(!is_local(&d.sessions[2], &d));
            let rows = visible_sessions(&d, "", false, true);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].address, "alice/项目-codex");
        }

        #[test]
        fn filters_cover_unicode_paths_activity_and_case_insensitive_repo_names() {
            let d = directory();
            for query in ["项目 空格", "reason", "REVIEW unicode", "feat/desktop"] {
                assert_eq!(visible_sessions(&d, query, false, false).len(), 3);
            }
            assert_eq!(visible_sessions(&d, "", true, false).len(), 2);
            assert_eq!(visible_sessions(&d, "", true, true).len(), 1);
            assert!(visible_sessions(&d, "absent", false, false).is_empty());
            assert!(visible_sessions(&d, "remote", true, false).is_empty());
        }
    }
}
