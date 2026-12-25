use super::Daemon;
use crate::util;
use anyhow::Result;
use serde_json::{Value, json};

impl Daemon {
    pub(super) fn diagnostics(&self) -> Result<Value> {
        let g = self.inner.lock().unwrap();
        let now = util::now_ms();
        let mut live = g.live.values().filter(|l| !l.expired(now));
        let mut sessions = Vec::new();
        for l in live.by_ref().take(64) {
            let (unread, oldest) = g.store.queue_health(&self.addr(&l.name))?;
            sessions.push(json!({
                "agent": crate::usage::family(&l.reg.agent), "tier": l.reg.tier,
                "status": l.status.as_ref().map_or("live", |(s, _)| s.as_str()),
                "hookAgeMs": l.last_hook.map(|at| now.saturating_sub(at).max(0)),
                "sessionLinked": l.reg.agent_session_id.as_ref().is_some_and(|id| l.reg.key == format!("{}:{id}", l.reg.agent)),
                "adapterConnected": l.mcp_push && l.conn.is_some_and(|id| g.conns.contains_key(&id)),
                "unread": unread, "queueAgeMs": oldest.map(|at| now.saturating_sub(at).max(0)),
            }));
        }
        // These snapshots leave the machine: no names, paths, conversation ids, or message contents.
        Ok(json!({"observedAt": now, "sessions": sessions, "truncated": live.next().is_some()}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{Request, SessionReg, Tier};
    use std::sync::Arc;

    #[tokio::test]
    async fn diagnostics_omits_expired_sessions_without_touching_session_state() {
        let d = Arc::new(super::super::test_daemon(Default::default()));
        let register = |agent: &str, conn| {
            let reg = SessionReg {
                key: format!("{agent}:test"),
                agent: agent.into(),
                cwd: "/work/api".into(),
                agent_session_id: Some("test".into()),
                pid: None,
                tier: Tier::Turn,
                name: None,
                claude_dir: None,
                unsigned_push: false,
            };
            d.register(conn, reg, Default::default()).unwrap().name
        };
        let live = register("gemini", Some(1));
        let expired = register("codex", None);
        {
            let mut g = d.inner.lock().unwrap();
            let expired_since = util::now_ms() - super::super::sessions::HOOK_TTL.as_millis() as i64 - 1_000;
            g.live.get_mut("codex:test").unwrap().last_hook = Some(expired_since);
            for name in [&live, &expired] {
                g.store.touch_session(name, 1).unwrap();
            }
        }

        let health = d.handle(2, Request::Diagnostics).await.unwrap();
        let sessions = health["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 1, "{health}");
        assert_eq!(sessions[0]["agent"], "gemini");
        let g = d.inner.lock().unwrap();
        for name in [&live, &expired] {
            assert_eq!(g.store.session_by_name(name).unwrap().unwrap().last_seen, 1, "{name}");
        }
        assert!(g.live.contains_key("codex:test"), "diagnostics pruned an expired session");
    }
}
