use super::*;
use crate::{
    config::{Config, Policy},
    daemon::{directory::Target, test_daemon},
    git::GitInfo,
    proto::{Approval, Attachment, SessionReg, Tier},
    store::{Remembered, Store},
    team::{Signed, TeamState},
};
use iroh::SecretKey;

struct Team {
    daemon: Arc<Daemon>,
    source: SecretKey,
    laptop: SecretKey,
    stranger: SecretKey,
}

fn team(anchor: bool) -> Team {
    configured(Config { person: Some("alex".into()), anchor, ..Default::default() })
}

fn configured(cfg: Config) -> Team {
    let offering = cfg.anchor;
    let daemon = Arc::new(test_daemon(cfg));
    let (source, laptop, stranger) = (SecretKey::generate(), SecretKey::generate(), SecretKey::generate());
    let mut roster = TeamState::found("acme", &daemon.person, &daemon.machine, &daemon.key);
    for (key, person, machine) in
        [(&source, "alex", "cloud"), (&laptop, "alex", "laptop"), (&stranger, "bob", "desktop")]
    {
        roster.put_member(&daemon.key, key.public(), person, machine, true);
    }
    roster.select_anchor(&daemon.key, Some(if offering { daemon.key.public() } else { laptop.public() })).unwrap();
    roster.trust_anchor(&source, daemon.key.public()).unwrap();
    roster.trust_anchor(&laptop, daemon.key.public()).unwrap();
    daemon.inner.lock().unwrap().team = Some(roster);
    Team { daemon, source, laptop, stranger }
}

/// Reading the team checks every member's sign-in proof, and this happens every two seconds and at every change of a
/// session, for each teammate's machine.
#[test]
fn a_team_that_keeps_no_mail_is_not_checked_again_for_it() {
    use crate::proof::tests::{CHECKS, proof};
    let checks = |f: &dyn Fn()| {
        let before = CHECKS.get();
        f();
        CHECKS.get() - before
    };
    let daemon = Arc::new(test_daemon(Config { person: Some("alex".into()), ..Default::default() }));
    let mut roster = TeamState::found("acme", "alex", "studio", &daemon.key);
    assert!(roster.attest(&daemon.key.public(), &proof("u_alex", "alex", &daemon.key.public())));
    let laptop = SecretKey::generate().public();
    roster.put_member(&daemon.key, laptop, "alex", "laptop", true);
    for i in 0..20 {
        let (id, name) = (SecretKey::generate().public(), format!("bob{i}"));
        roster.put_member(&daemon.key, id, &name, "desktop", true);
        assert!(roster.attest(&id, &proof(&format!("u_{name}"), &name, &id)));
    }
    daemon.inner.lock().unwrap().team = Some(roster);
    assert_eq!(checks(&|| assert_eq!(daemon.selected_anchor(), None)), 0, "nobody chose an anchor");
    let own = HashSet::from([daemon.key.public(), laptop]);
    assert_eq!(checks(&|| assert_eq!(daemon.own_machines(), own)), 21, "each proof once, for all machines together");
}

fn message() -> Message {
    Message {
        id: ulid::Ulid::generate().to_string(),
        from: "alex/terminal".into(),
        from_agent: Some("cli".into()),
        from_repo: None,
        to: "alex/inbox".into(),
        via: None,
        reply_to: None,
        body: "Please continue this task.".into(),
        wake: false,
        notify: false,
        sent_at: util::now_ms(),
        approval: None,
        files: Vec::new(),
    }
}

fn permanent(names: &[&str]) -> Presence {
    Presence {
        features: vec![FEATURE.into()],
        mailboxes: names.iter().map(|n| n.to_string()).collect(),
        ..Default::default()
    }
}

fn advertised(machine: EndpointId, names: &[&str]) -> Remote {
    Remote {
        presence: Presence {
            features: vec!["anchor".into(), FEATURE.into(), RECEIPTS.into()],
            anchor_routes: vec![MailboxRoute { machine, names: names.iter().map(|n| n.to_string()).collect() }],
            ..Default::default()
        },
        last_seen: util::now_ms(),
        online: true,
    }
}

fn remember(d: &Daemon, name: &str, mailbox: bool) {
    let r = Remembered {
        name: name.into(),
        key: format!("cli:{name}"),
        agent: "cli".into(),
        cwd: "/".into(),
        repo: None,
        branch: None,
        doing: None,
        tier: Tier::Pull,
        last_seen: util::now_ms(),
        attached: true,
        mailbox,
    };
    d.inner.lock().unwrap().store.upsert_session(&r, &d.person).unwrap();
}

fn learn(t: &Team) {
    t.daemon.learn_mailboxes(&t.laptop.public(), &permanent(&["inbox"])).unwrap();
}

#[test]
fn anchor_advertisement_requires_local_opt_in() {
    for enabled in [false, true] {
        let t = team(enabled);
        let presence = t.daemon.presence_of(Vec::new());
        assert_eq!(presence.has("anchor"), enabled);
        assert!(presence.has(FEATURE), "receiving forwards is supported without offering custody");
        assert!(presence.has("files") && presence.has("images"), "what it takes besides is said as before");
        assert_eq!(t.daemon.anchor_local(), enabled);
    }
}

#[test]
fn only_active_own_machines_can_offer_or_receive_custody() {
    let t = team(true);
    learn(&t);
    let msg = message();
    for (source, target) in [
        (t.stranger.public(), t.laptop.public()),
        (t.source.public(), t.stranger.public()),
        (t.source.public(), t.daemon.key.public()),
        (SecretKey::generate().public(), t.laptop.public()),
    ] {
        assert!(t.daemon.accept_anchor(source, target, msg.clone()).is_err());
    }
    for altered in
        [Message { from: "bob/terminal".into(), ..msg.clone() }, Message { to: "bob/inbox".into(), ..msg.clone() }]
    {
        assert!(t.daemon.accept_anchor(t.source.public(), t.laptop.public(), altered).is_err());
    }
    t.daemon.inner.lock().unwrap().team.as_mut().unwrap().put_member(
        &t.daemon.key,
        t.source.public(),
        "alex",
        "cloud",
        false,
    );
    assert!(!t.daemon.same_owner(&t.source.public()));
    assert!(t.daemon.accept_anchor(t.source.public(), t.laptop.public(), msg).is_err());
    assert!(t.daemon.inner.lock().unwrap().store.anchor_pending().unwrap().is_empty());
}

#[test]
fn an_unconfigured_machine_does_not_accept_custody_or_learn_routes() {
    let t = team(false);
    learn(&t);
    assert!(t.daemon.saved_mailboxes(&t.daemon.inner.lock().unwrap()).is_empty());
    assert!(t.daemon.accept_anchor(t.source.public(), t.laptop.public(), message()).is_err());
}

#[test]
fn recipient_consent_gates_new_routes_and_custody_even_with_a_cached_route() {
    let t = team(true);
    let target = t.laptop.public();
    t.daemon.inner.lock().unwrap().team.as_mut().unwrap().anchors.remove(&target.to_string());
    learn(&t);
    assert!(t.daemon.saved_mailboxes(&t.daemon.inner.lock().unwrap()).is_empty());
    assert!(t.daemon.accept_anchor(t.source.public(), target, message()).is_err());
    {
        let mut g = t.daemon.inner.lock().unwrap();
        g.team.as_mut().unwrap().select_anchor(&t.laptop, Some(t.daemon.key.public())).unwrap();
    }
    learn(&t);
    let msg = message();
    t.daemon.accept_anchor(t.source.public(), target, msg.clone()).unwrap();
    t.daemon.inner.lock().unwrap().team.as_mut().unwrap().select_anchor(&t.laptop, None).unwrap();
    assert!(t.daemon.presence_of(Vec::new()).anchor_routes.is_empty(), "State-only withdrawal hides cached routes");
    assert!(t.daemon.accept_anchor(t.source.public(), target, message()).is_err());
    learn(&t);
    let g = t.daemon.inner.lock().unwrap();
    assert!(g.store.get(&format!("anchor-route:{target}")).unwrap().is_none());
    assert_eq!(g.store.anchor_pending().unwrap()[0].msg.id, msg.id, "accepted custody is retained");
}

#[test]
fn an_advertised_route_cannot_override_the_recipients_signed_choice() {
    let t = team(false);
    t.daemon.inner.lock().unwrap().team.as_mut().unwrap().select_anchor(&t.laptop, None).unwrap();
    t.daemon
        .inner
        .lock()
        .unwrap()
        .team
        .as_mut()
        .unwrap()
        .select_anchor(&t.daemon.key, Some(t.source.public()))
        .unwrap();
    let remotes = HashMap::from([(t.source.public(), advertised(t.laptop.public(), &["inbox"]))]);
    assert!(t.daemon.anchor_peer(&remotes, &t.laptop.public()).is_none());
    let g = t.daemon.inner.lock().unwrap();
    assert!(t.daemon.learned_routes(&g, &remotes).is_empty());
}

#[test]
fn trust_instructions_name_the_resolved_custodian_and_none_disables_handoffs() {
    let t = team(true);
    t.daemon.inner.lock().unwrap().team.as_mut().unwrap().select_anchor(&t.source, Some(t.laptop.public())).unwrap();
    let note = t.daemon.set_anchor("cloud", true).unwrap();
    assert!(note.contains("currently laptop"), "{note}");
    assert!(!note.contains("Enable"), "a trusted selector is not necessarily a custodian");
    assert!(t.daemon.set_anchor("none", false).unwrap().contains("disabled"));
}

#[tokio::test]
async fn ticks_without_a_usable_route_never_read_queued_payloads() {
    for enabled in [false, true] {
        let t = team(enabled);
        let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .bind_addr("127.0.0.1:0")
            .unwrap()
            .bind()
            .await
            .unwrap();
        let net = Net::isolated(&t.daemon, endpoint.clone());
        {
            let mut g = t.daemon.inner.lock().unwrap();
            g.team.as_mut().unwrap().select_anchor(&t.daemon.key, None).unwrap();
            for _ in 0..40 {
                g.store.outbox_add(&t.laptop.public().to_string(), &message(), None).unwrap();
            }
        }
        for _ in 0..60 {
            t.daemon.anchor_flush(&net).unwrap();
        }
        t.daemon
            .inner
            .lock()
            .unwrap()
            .team
            .as_mut()
            .unwrap()
            .select_anchor(&t.daemon.key, Some(t.laptop.public()))
            .unwrap();
        for _ in 0..60 {
            t.daemon.anchor_flush(&net).unwrap();
        }
        assert_eq!(t.daemon.inner.lock().unwrap().store.outbox_reads.get(), 0);
        endpoint.close().await;
    }
}

#[tokio::test]
async fn a_disabled_unselected_anchor_still_expires_custody() {
    let t = team(false);
    let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .bind_addr("127.0.0.1:0")
        .unwrap()
        .bind()
        .await
        .unwrap();
    let net = Net::isolated(&t.daemon, endpoint.clone());
    let mut msg = message();
    msg.sent_at -= ANCHOR_TTL_MS + 1;
    {
        let mut g = t.daemon.inner.lock().unwrap();
        g.team.as_mut().unwrap().select_anchor(&t.daemon.key, None).unwrap();
        g.store
            .anchor_accept(&t.source.public().to_string(), &t.laptop.public().to_string(), &msg, msg.sent_at)
            .unwrap();
    }
    assert!(t.daemon.presence_of(Vec::new()).has("anchor"));
    t.daemon.anchor_flush(&net).unwrap();
    {
        let g = t.daemon.inner.lock().unwrap();
        assert!(g.store.anchor_pending().unwrap().is_empty());
        assert_eq!(
            g.store
                .anchor_result(&t.source.public().to_string(), &t.laptop.public().to_string(), &msg.id, util::now_ms())
                .unwrap()
                .as_deref(),
            Some("expired")
        );
    }
    assert!(!t.daemon.presence_of(Vec::new()).has("anchor"));
    endpoint.close().await;
}

#[tokio::test]
async fn transient_popups_cannot_claim_queued_anchor_custody() {
    let t = team(true);
    let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .bind_addr("127.0.0.1:0")
        .unwrap()
        .bind()
        .await
        .unwrap();
    let net = Net::isolated(&t.daemon, endpoint.clone());
    let popup = Message { to: "alex".into(), notify: true, ..message() };
    assert!(net.send_anchor(t.laptop.public(), "laptop", &popup).await.is_none());
    assert!(t.daemon.inner.lock().unwrap().store.anchor_pending().unwrap().is_empty());
    endpoint.close().await;
}

#[tokio::test]
async fn held_payloads_are_loaded_only_for_due_capable_connections() {
    let t = team(true);
    learn(&t);
    let msg = message();
    t.daemon.accept_anchor(t.source.public(), t.laptop.public(), msg.clone()).unwrap();
    let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .secret_key(t.daemon.key.clone())
        .bind_addr("127.0.0.1:0")
        .unwrap()
        .bind()
        .await
        .unwrap();
    let net = Net::isolated(&t.daemon, endpoint.clone());
    for _ in 0..120 {
        t.daemon.anchor_flush(&net).unwrap();
    }
    assert_eq!(t.daemon.inner.lock().unwrap().store.anchor_payload_reads.get(), 0);
    let other = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .secret_key(t.laptop.clone())
        .bind_addr("127.0.0.1:0")
        .unwrap()
        .alpns(vec![crate::net::ALPN.to_vec()])
        .bind()
        .await
        .unwrap();
    let (mut unsupported, _unsupported_connection) = net.test_connect(&other, Presence::default()).await;
    t.daemon.anchor_flush(&net).unwrap();
    assert!(unsupported.try_recv().is_err());
    assert_eq!(t.daemon.inner.lock().unwrap().store.anchor_payload_reads.get(), 0);
    let (mut frames, _connection) = net.test_connect(&other, permanent(&["inbox"])).await;
    t.daemon.anchor_flush(&net).unwrap();
    let Wire::Forward { source, msg: forwarded } = frames.try_recv().unwrap() else { panic!("expected forward") };
    assert_eq!(source, t.source.public());
    assert_eq!(serde_json::to_value(&forwarded).unwrap(), serde_json::to_value(&msg).unwrap());
    for _ in 0..120 {
        t.daemon.anchor_flush(&net).unwrap();
    }
    assert!(frames.try_recv().is_err());
    assert_eq!(t.daemon.inner.lock().unwrap().store.anchor_payload_reads.get(), 1);
    // A later retry can load the same envelope again; the earlier attempt never released custody.
    net.anchor_attempt_done(t.laptop.public(), &msg.id);
    net.test_answered(&t.laptop.public(), &msg.id);
    t.daemon.anchor_flush(&net).unwrap();
    assert!(matches!(frames.try_recv().unwrap(), Wire::Forward { .. }));
    assert_eq!(t.daemon.inner.lock().unwrap().store.anchor_payload_reads.get(), 2);
    t.daemon.forward_done(&t.laptop.public(), &msg.id, "queued", "").unwrap();
    assert!(t.daemon.inner.lock().unwrap().store.anchor_pending_meta().unwrap().is_empty());
    endpoint.close().await;
    other.close().await;
}

#[tokio::test]
async fn sender_payloads_wait_for_the_anchors_capability_and_retry_guard() {
    let t = team(false);
    {
        let mut g = t.daemon.inner.lock().unwrap();
        let state = g.team.as_mut().unwrap();
        state.select_anchor(&t.daemon.key, Some(t.source.public())).unwrap();
        state.select_anchor(&t.source, Some(t.source.public())).unwrap();
        state.select_anchor(&t.laptop, Some(t.source.public())).unwrap();
    }
    let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .secret_key(t.daemon.key.clone())
        .bind_addr("127.0.0.1:0")
        .unwrap()
        .bind()
        .await
        .unwrap();
    let other = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .secret_key(t.source.clone())
        .bind_addr("127.0.0.1:0")
        .unwrap()
        .alpns(vec![crate::net::ALPN.to_vec()])
        .bind()
        .await
        .unwrap();
    let net = Net::isolated(&t.daemon, endpoint.clone());
    let messages = [message(), message()];
    for msg in &messages {
        t.daemon.inner.lock().unwrap().store.outbox_add(&t.laptop.public().to_string(), msg, None).unwrap();
    }
    let ordinary = Message { to: "alex/ordinary".into(), ..message() };
    {
        let g = t.daemon.inner.lock().unwrap();
        g.store.record_sent("cli:terminal", &ordinary, "alex/ordinary@laptop", "queued").unwrap();
        g.store.outbox_add(&t.laptop.public().to_string(), &ordinary, None).unwrap();
    }
    let old = Message { sent_at: util::now_ms() - ANCHOR_TTL_MS - 1, ..message() };
    t.daemon.inner.lock().unwrap().store.outbox_add(&t.laptop.public().to_string(), &old, None).unwrap();
    let p = advertised(t.laptop.public(), &["inbox"]).presence;
    let mut incomplete = p.clone();
    incomplete.features.retain(|f| f != RECEIPTS);
    let (mut unsupported, _unsupported_connection) = net.test_connect(&other, incomplete).await;
    t.daemon.anchor_flush(&net).unwrap();
    assert_eq!(t.daemon.inner.lock().unwrap().store.outbox_reads.get(), 0);
    assert!(unsupported.try_recv().is_err());
    assert!(
        t.daemon.inner.lock().unwrap().store.outbox_message(&t.laptop.public().to_string(), &old.id).unwrap().is_none(),
        "missing receipt support must not stop outbox expiry"
    );
    let (mut frames, _connection) = net.test_connect(&other, p).await;
    t.daemon.anchor_flush(&net).unwrap();
    for original in &messages {
        let Wire::Anchor { target, msg } = frames.try_recv().unwrap() else { panic!("expected handoff") };
        assert_eq!(target, t.laptop.public());
        assert_eq!(serde_json::to_value(msg).unwrap(), serde_json::to_value(original).unwrap());
    }
    for _ in 0..120 {
        t.daemon.anchor_flush(&net).unwrap();
    }
    assert_eq!(t.daemon.inner.lock().unwrap().store.outbox_reads.get(), 2);
    assert!(frames.try_recv().is_err());
    net.anchor_attempt_done(t.source.public(), &messages[0].id);
    net.test_answered(&t.source.public(), &messages[0].id);
    t.daemon.anchor_flush(&net).unwrap();
    assert!(matches!(frames.try_recv().unwrap(), Wire::Anchor { msg, .. } if msg.id == messages[0].id));
    assert!(frames.try_recv().is_err());
    assert_eq!(t.daemon.inner.lock().unwrap().store.outbox_reads.get(), 3);
    let mut expired = message();
    expired.sent_at -= ANCHOR_TTL_MS + 1;
    t.daemon.inner.lock().unwrap().store.outbox_add(&t.laptop.public().to_string(), &expired, None).unwrap();
    t.daemon.anchor_flush(&net).unwrap();
    {
        let g = t.daemon.inner.lock().unwrap();
        assert_eq!(g.store.outbox_reads.get(), 3, "expiry must not load a blocked outbox");
        assert_eq!(g.store.outbox_meta_for(&t.laptop.public().to_string(), util::now_ms()).unwrap().0.len(), 3);
    }
    endpoint.close().await;
    other.close().await;
}

#[tokio::test]
async fn local_custody_attempts_skip_backed_off_outbox_bodies() {
    let t = team(true);
    learn(&t);
    let msg = message();
    t.daemon.inner.lock().unwrap().store.outbox_add(&t.laptop.public().to_string(), &msg, None).unwrap();
    let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .secret_key(t.daemon.key.clone())
        .bind_addr("127.0.0.1:0")
        .unwrap()
        .bind()
        .await
        .unwrap();
    let net = Net::isolated(&t.daemon, endpoint.clone());
    assert!(net.anchor_attempt(t.daemon.key.public(), &msg.id, Some(t.laptop.public())));
    for _ in 0..120 {
        t.daemon.anchor_flush(&net).unwrap();
    }
    assert_eq!(t.daemon.inner.lock().unwrap().store.outbox_reads.get(), 0);
    net.anchor_attempt_done(t.daemon.key.public(), &msg.id);
    t.daemon.anchor_flush(&net).unwrap();
    {
        let g = t.daemon.inner.lock().unwrap();
        assert_eq!(g.store.outbox_reads.get(), 1);
        assert_eq!(g.store.anchor_pending_meta().unwrap()[0].id, msg.id);
        assert!(g.store.outbox_meta_for(&t.laptop.public().to_string(), util::now_ms()).unwrap().0.is_empty());
    }
    endpoint.close().await;
}

#[tokio::test]
async fn offline_expiry_and_cancellation_bypass_payload_retry_backoff() {
    let t = team(true);
    learn(&t);
    let expired = Message { sent_at: util::now_ms() - ANCHOR_TTL_MS, ..message() };
    let cancelled = message();
    let retained = message();
    {
        let g = t.daemon.inner.lock().unwrap();
        for msg in [&expired, &cancelled, &retained] {
            g.store
                .anchor_accept(&t.source.public().to_string(), &t.laptop.public().to_string(), msg, msg.sent_at)
                .unwrap();
        }
        g.store.anchor_cancel(&cancelled.id).unwrap();
    }
    let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .secret_key(t.daemon.key.clone())
        .bind_addr("127.0.0.1:0")
        .unwrap()
        .bind()
        .await
        .unwrap();
    let net = Net::isolated(&t.daemon, endpoint.clone());
    for msg in [&expired, &cancelled, &retained] {
        assert!(net.anchor_attempt(t.laptop.public(), &msg.id, None));
    }
    t.daemon.anchor_flush(&net).unwrap();
    {
        let g = t.daemon.inner.lock().unwrap();
        assert_eq!(g.store.anchor_payload_reads.get(), 2, "only final notices need bodies while offline");
        assert_eq!(g.store.anchor_pending_meta().unwrap()[0].id, retained.id);
        for (msg, expected) in [(&expired, "expired"), (&cancelled, "rejected")] {
            assert_eq!(
                g.store
                    .anchor_result(
                        &t.source.public().to_string(),
                        &t.laptop.public().to_string(),
                        &msg.id,
                        util::now_ms()
                    )
                    .unwrap()
                    .as_deref(),
                Some(expected)
            );
        }
    }
    for _ in 0..120 {
        t.daemon.anchor_flush(&net).unwrap();
    }
    assert_eq!(t.daemon.inner.lock().unwrap().store.anchor_payload_reads.get(), 2);
    endpoint.close().await;
}

#[test]
fn learning_keeps_explicit_permanent_mailboxes_and_ignores_other_sessions_and_anchors() {
    let t = team(true);
    let mut p = permanent(&["inbox"]);
    p.known = vec!["ordinary".into()];
    p.kept = vec!["ordinary".into()];
    p.anchor_routes = vec![MailboxRoute { machine: t.source.public(), names: vec!["invented".into()] }];
    t.daemon.learn_mailboxes(&t.laptop.public(), &p).unwrap();
    t.daemon.learn_mailboxes(&t.stranger.public(), &permanent(&["not-ours"])).unwrap();
    let g = t.daemon.inner.lock().unwrap();
    let routes = t.daemon.saved_mailboxes(&g);
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].machine, t.laptop.public());
    assert_eq!(routes[0].names, ["inbox"]);
}

#[test]
fn live_and_offline_permanent_mailboxes_are_announced_without_ordinary_sessions() {
    let t = team(false);
    remember(&t.daemon, "inbox", true);
    remember(&t.daemon, "ordinary", false);
    let reg = SessionReg {
        key: "cli:terminal".into(),
        agent: "cli".into(),
        cwd: "/".into(),
        agent_session_id: None,
        claude_dir: None,
        pid: None,
        tier: Tier::Pull,
        name: Some("terminal".into()),
    };
    t.daemon.register(Some(1), reg, GitInfo::default()).unwrap();
    let row = t.daemon.row("terminal", "cli", "/", None);
    let p = t.daemon.presence_of(vec![row]);
    assert_eq!(p.mailboxes, ["inbox", "terminal"]);
    assert!(p.known.contains(&"inbox".into()));
    assert!(!p.mailboxes.contains(&"ordinary".into()));
    assert!(!p.known.contains(&"terminal".into()), "the terminal is live");
}

#[test]
fn a_fresh_workspace_resolves_a_saved_destination_only_from_its_own_online_anchor() {
    let t = team(false);
    t.daemon
        .inner
        .lock()
        .unwrap()
        .team
        .as_mut()
        .unwrap()
        .select_anchor(&t.daemon.key, Some(t.source.public()))
        .unwrap();
    let remotes = HashMap::from([(t.source.public(), advertised(t.laptop.public(), &["inbox"]))]);
    let g = t.daemon.inner.lock().unwrap();
    let targets = t.daemon.resolve(&g, &remotes, "alex/inbox@laptop", None).unwrap();
    assert!(
        matches!(targets.as_slice(), [Target::Remote { machine, online: false, .. }] if *machine == t.laptop.public())
    );
    drop(g);
    assert_eq!(t.daemon.anchor_peer(&remotes, &t.laptop.public()), Some(t.source.public()));
    let mut offline = remotes.clone();
    offline.get_mut(&t.source.public()).unwrap().online = false;
    assert!(t.daemon.anchor_peer(&offline, &t.laptop.public()).is_none());
    let foreign = HashMap::from([(t.stranger.public(), advertised(t.laptop.public(), &["inbox"]))]);
    let g = t.daemon.inner.lock().unwrap();
    assert!(t.daemon.resolve(&g, &foreign, "alex/inbox@laptop", None).is_err());
}

#[test]
fn direct_presence_wins_over_an_anchors_old_route_including_a_removed_mailbox() {
    let t = team(false);
    let mut remotes = HashMap::from([(t.source.public(), advertised(t.laptop.public(), &["inbox"]))]);
    remotes.insert(t.laptop.public(), Remote { presence: permanent(&[]), online: true, last_seen: util::now_ms() });
    let g = t.daemon.inner.lock().unwrap();
    assert!(t.daemon.resolve(&g, &remotes, "alex/inbox@laptop", None).is_err());
    drop(g);
    let mut p = permanent(&["inbox"]);
    let mut row = t.daemon.row("inbox", "cli", "/", None);
    row.tier = Tier::Pull;
    p.sessions.push(row);
    remotes.get_mut(&t.laptop.public()).unwrap().presence = p;
    let g = t.daemon.inner.lock().unwrap();
    let targets = t.daemon.resolve(&g, &remotes, "alex/inbox@laptop", None).unwrap();
    assert!(
        matches!(targets.as_slice(), [Target::Remote { machine, online: true, .. }] if *machine == t.laptop.public())
    );
}

#[test]
fn routes_to_a_teammates_or_revoked_machine_are_not_discovered() {
    let t = team(false);
    let mut remotes = HashMap::from([(t.source.public(), advertised(t.stranger.public(), &["inbox"]))]);
    {
        let g = t.daemon.inner.lock().unwrap();
        assert!(t.daemon.learned_routes(&g, &remotes).is_empty());
    }
    remotes.get_mut(&t.source.public()).unwrap().presence.anchor_routes[0].machine = t.laptop.public();
    t.daemon.inner.lock().unwrap().team.as_mut().unwrap().put_member(
        &t.daemon.key,
        t.laptop.public(),
        "alex",
        "laptop",
        false,
    );
    assert!(t.daemon.learned_routes(&t.daemon.inner.lock().unwrap(), &remotes).is_empty());
    assert!(t.daemon.anchor_peer(&remotes, &t.laptop.public()).is_none());
}

#[test]
fn an_unknown_mailbox_is_refused_and_the_senders_direct_copy_survives() {
    let t = team(true);
    let msg = message();
    t.daemon.inner.lock().unwrap().store.outbox_add(&t.laptop.public().to_string(), &msg, None).unwrap();
    let error = t.daemon.accept_anchor(t.source.public(), t.laptop.public(), msg.clone()).unwrap_err();
    assert!(error.to_string().contains("unknown permanent mailbox"), "{error}");
    let pending = t.daemon.outbox_for(&t.laptop.public());
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, msg.id);
}

#[test]
fn recipient_acknowledgments_are_bound_to_the_target_and_final_delivery_state() {
    let t = team(true);
    learn(&t);
    let msg = message();
    t.daemon.accept_anchor(t.source.public(), t.laptop.public(), msg.clone()).unwrap();
    t.daemon.forward_done(&t.source.public(), &msg.id, "queued", "").unwrap();
    for state in ["retry", "stored", "unknown"] {
        t.daemon.forward_done(&t.laptop.public(), &msg.id, state, "").unwrap();
    }
    assert_eq!(t.daemon.inner.lock().unwrap().store.anchor_pending().unwrap().len(), 1);
    t.daemon.forward_done(&t.laptop.public(), &msg.id, "queued", "saved").unwrap();
    assert!(t.daemon.inner.lock().unwrap().store.anchor_pending().unwrap().is_empty());
    t.daemon.accept_anchor(t.source.public(), t.laptop.public(), msg).unwrap();
    assert!(
        t.daemon.inner.lock().unwrap().store.anchor_pending().unwrap().is_empty(),
        "a lost acceptance ack cannot resurrect completed mail"
    );
}

#[test]
fn refusal_releases_the_payload_with_one_owner_visible_notice() {
    let t = team(true);
    learn(&t);
    let msg = message();
    t.daemon.accept_anchor(t.source.public(), t.laptop.public(), msg.clone()).unwrap();
    for _ in 0..2 {
        t.daemon.forward_done(&t.laptop.public(), &msg.id, "refused", "mailbox removed").unwrap();
    }
    let g = t.daemon.inner.lock().unwrap();
    assert!(g.store.anchor_pending().unwrap().is_empty());
    let notices = g.store.unread(&t.daemon.addr(NOTICE_INBOX)).unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].reply_to.as_deref(), Some(msg.id.as_str()));
    assert!(notices[0].body.contains("mailbox removed"));
}

#[test]
fn forwards_preserve_the_source_terminal_machine_and_its_signed_approval() {
    let t = team(false);
    remember(&t.daemon, "inbox", true);
    let mut msg = message();
    let approval = Signed::new(
        Approval {
            about: "01REQUEST".into(),
            asker: "alex/inbox".into(),
            approver: "alex".into(),
            approved: true,
            question: "Continue?".into(),
            request: "Please continue.".into(),
            note: "yes".into(),
            at: util::now_ms(),
            images: None,
        },
        &t.source,
        "acme",
        "approval",
    );
    msg.approval = Some(Box::new(approval.clone()));
    // The request it answers, sent from that mailbox.
    let request =
        Message { id: "01REQUEST".into(), from: "alex/inbox".into(), to: "alex/terminal".into(), ..message() };
    t.daemon.inner.lock().unwrap().store.record_sent("cli:inbox", &request, "alex/terminal@cloud", "queued").unwrap();
    let (state, _) = t.daemon.receive_forward(t.laptop.public(), t.source.public(), msg.clone()).unwrap();
    assert_eq!(state, "queued");
    let kept = t.daemon.inner.lock().unwrap().store.message(&msg.id).unwrap().unwrap();
    assert_eq!(kept.from, "alex/terminal@cloud");
    assert_eq!(kept.approval.unwrap().body, approval.body);
    assert!(!kept.body.contains("didn't verify"));
}

#[test]
fn forwards_cannot_impersonate_other_owners_or_target_an_ordinary_session() {
    let t = team(false);
    remember(&t.daemon, "inbox", true);
    remember(&t.daemon, "ordinary", false);
    let msg = message();
    assert!(t.daemon.receive_forward(t.stranger.public(), t.source.public(), msg.clone()).is_err());
    assert!(
        t.daemon.receive_forward(t.source.public(), t.source.public(), msg.clone()).is_err(),
        "an own machine is not enough; the forwarding anchor must be selected"
    );
    assert!(t.daemon.receive_forward(t.laptop.public(), t.stranger.public(), msg.clone()).is_err());
    assert!(
        t.daemon
            .receive_forward(
                t.laptop.public(),
                t.source.public(),
                Message { from: "bob/terminal".into(), ..msg.clone() }
            )
            .is_err()
    );
    let (state, _) = t
        .daemon
        .receive_forward(t.laptop.public(), t.source.public(), Message { to: "alex/ordinary".into(), ..msg })
        .unwrap();
    assert_eq!(state, "refused");
    assert!(t.daemon.inner.lock().unwrap().store.unread("alex/inbox").unwrap().is_empty());
}

#[test]
fn forwarded_messages_expire_at_seven_days() {
    let t = team(false);
    remember(&t.daemon, "inbox", true);
    let mut msg = message();
    msg.sent_at -= ANCHOR_TTL_MS;
    assert!(t.daemon.receive_forward(t.laptop.public(), t.source.public(), msg).is_err());
    assert!(t.daemon.inner.lock().unwrap().store.unread("alex/inbox").unwrap().is_empty());
}

#[test]
fn forwarded_messages_cannot_put_their_original_send_time_far_in_the_future() {
    let t = team(false);
    remember(&t.daemon, "inbox", true);
    let mut msg = message();
    msg.sent_at = i64::MAX;
    assert!(t.daemon.receive_forward(t.laptop.public(), t.source.public(), msg).is_err());
}

#[test]
fn forwarded_mail_respects_destination_hold_and_refuse_policies() {
    for policy in [Policy::Hold, Policy::Refuse] {
        let mut cfg = Config { person: Some("alex".into()), ..Default::default() };
        cfg.inbound.default = policy;
        let t = configured(cfg);
        remember(&t.daemon, "inbox", true);
        let msg = message();
        let (state, _) = t.daemon.receive_forward(t.laptop.public(), t.source.public(), msg.clone()).unwrap();
        let g = t.daemon.inner.lock().unwrap();
        if policy == Policy::Hold {
            assert_eq!(state, "held");
            assert_eq!(g.store.held().unwrap()[0].id, msg.id);
        } else {
            assert_eq!(state, "refused");
            assert!(!g.store.has(&msg.id).unwrap());
        }
        assert!(g.store.unread("alex/inbox").unwrap().is_empty());
    }
}

#[test]
fn direct_and_forwarded_delivery_save_one_message_and_one_set_of_files() {
    let t = team(false);
    let inbox = std::env::temp_dir().join(format!("reason-network-forward-{}", ulid::Ulid::generate()));
    t.daemon.inner.lock().unwrap().store = Store::open(std::path::Path::new(":memory:"), inbox.clone()).unwrap();
    remember(&t.daemon, "inbox", true);
    let mut msg = message();
    msg.files.push(Attachment { name: "handoff.md".into(), content: "saved work".into(), ..Default::default() });
    t.daemon.receive(t.source.public(), msg.clone()).unwrap();
    t.daemon.receive_forward(t.laptop.public(), t.source.public(), msg.clone()).unwrap();
    let saved = t.daemon.inner.lock().unwrap().store.unread("alex/inbox").unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].id, msg.id);
    assert_eq!(std::fs::read_to_string(saved[0].files[0].path.as_ref().unwrap()).unwrap(), "saved work");
    assert_eq!(std::fs::read_dir(&inbox).unwrap().count(), 1);
    let counts = t.daemon.inner.lock().unwrap().store.counts(util::now_ms()).unwrap();
    assert_eq!(counts.iter().map(|d| d.received).sum::<u64>(), 1);
    drop(t);
    std::fs::remove_dir_all(inbox).unwrap();
}

#[test]
fn missing_mailbox_presence_withdraws_discovery_without_discarding_custody() {
    let t = team(true);
    learn(&t);
    let msg = message();
    t.daemon.accept_anchor(t.source.public(), t.laptop.public(), msg.clone()).unwrap();
    t.daemon.learn_mailboxes(&t.laptop.public(), &permanent(&[])).unwrap();
    let g = t.daemon.inner.lock().unwrap();
    assert!(t.daemon.saved_mailboxes(&g).is_empty());
    let held = g.store.anchor_pending().unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].msg.id, msg.id);
    assert!(!held[0].cancelled);
    assert!(g.store.unread(&t.daemon.addr(NOTICE_INBOX)).unwrap().is_empty());
}

#[test]
fn losing_protocol_support_invalidates_routes_without_trusting_old_known_names() {
    let t = team(true);
    learn(&t);
    let msg = message();
    t.daemon.accept_anchor(t.source.public(), t.laptop.public(), msg.clone()).unwrap();
    let old = Presence { known: vec!["inbox".into()], kept: vec!["inbox".into()], ..Default::default() };
    t.daemon.learn_mailboxes(&t.laptop.public(), &old).unwrap();
    assert!(t.daemon.saved_mailboxes(&t.daemon.inner.lock().unwrap()).is_empty());
    assert!(t.daemon.accept_anchor(t.source.public(), t.laptop.public(), message()).is_err());
    let held = t.daemon.inner.lock().unwrap().store.anchor_pending().unwrap();
    assert_eq!(held[0].msg.id, msg.id);
    assert_eq!(held[0].msg.sent_at, msg.sent_at);
    assert!(!held[0].cancelled);
}

#[test]
fn local_removal_drops_routes_and_held_mail() {
    let t = team(true);
    learn(&t);
    t.daemon.accept_anchor(t.source.public(), t.laptop.public(), message()).unwrap();
    t.daemon.remove("alex/laptop").unwrap();
    let g = t.daemon.inner.lock().unwrap();
    assert!(t.daemon.saved_mailboxes(&g).is_empty());
    assert!(g.store.anchor_pending().unwrap().is_empty());
    assert_eq!(g.store.unread(&t.daemon.addr(NOTICE_INBOX)).unwrap().len(), 1);
}

#[test]
fn merged_revocation_of_the_source_releases_its_mail_and_keeps_unrelated_routes() {
    let t = team(true);
    learn(&t);
    t.daemon.accept_anchor(t.source.public(), t.laptop.public(), message()).unwrap();
    let mut revoked = t.daemon.team_state().unwrap();
    revoked.put_member(&t.daemon.key, t.source.public(), "alex", "cloud", false);
    t.daemon.merge_state(&revoked);
    let g = t.daemon.inner.lock().unwrap();
    assert!(!g.team.as_ref().unwrap().is_active(&t.source.public()));
    assert!(g.store.anchor_pending().unwrap().is_empty());
    assert_eq!(t.daemon.saved_mailboxes(&g).len(), 1);
    assert_eq!(g.store.unread(&t.daemon.addr(NOTICE_INBOX)).unwrap().len(), 1);
}

/// A real database lets a separate connection fail just notice inserts, while roster writes still work.
fn fail_notices(t: &Team) -> (std::path::PathBuf, rusqlite::Connection) {
    let dir = std::env::temp_dir().join(format!("reason-network-anchor-failure-{}", ulid::Ulid::generate()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("network.db");
    let store = Store::open(&path, dir.join("inbox")).unwrap();
    let roster = t.daemon.team_state().unwrap();
    store.set("team", &serde_json::to_string(&roster).unwrap()).unwrap();
    t.daemon.inner.lock().unwrap().store = store;
    let db = rusqlite::Connection::open(path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_anchor_notice BEFORE INSERT ON messages BEGIN SELECT RAISE(FAIL, 'notice failed'); END;",
    )
    .unwrap();
    (dir, db)
}

#[test]
fn failed_pin_persistence_keeps_both_live_and_saved_routing_unchanged() {
    let t = team(true);
    let (dir, db) = fail_notices(&t);
    let original = t.daemon.selected_anchor();
    db.execute_batch(
        "CREATE TRIGGER fail_pin BEFORE INSERT ON kv WHEN NEW.key='team' BEGIN SELECT RAISE(FAIL,'disk failed'); END;",
    )
    .unwrap();
    assert!(t.daemon.set_anchor("laptop", false).is_err());
    assert_eq!(t.daemon.selected_anchor(), original);
    let saved: TeamState =
        serde_json::from_str(&t.daemon.inner.lock().unwrap().store.get("team").unwrap().unwrap()).unwrap();
    assert_eq!(saved.selected_anchor(&t.daemon.key.public()), original);
    drop(db);
    drop(t);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn missing_presence_does_not_cancel_custody_even_when_notice_inserts_fail() {
    let t = team(true);
    let (dir, db) = fail_notices(&t);
    learn(&t);
    let msg = message();
    t.daemon.accept_anchor(t.source.public(), t.laptop.public(), msg.clone()).unwrap();
    t.daemon.learn_mailboxes(&t.laptop.public(), &permanent(&[])).unwrap();
    let pending = t.daemon.inner.lock().unwrap().store.anchor_pending().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].msg.id, msg.id);
    assert!(!pending[0].cancelled);
    t.daemon.learn_mailboxes(&t.laptop.public(), &permanent(&["inbox"])).unwrap();
    assert!(!t.daemon.inner.lock().unwrap().store.anchor_pending().unwrap()[0].cancelled);
    drop(db);
    drop(t);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn failed_drop_notice_cannot_prevent_a_local_revocation_from_becoming_durable() {
    let t = team(true);
    let (dir, db) = fail_notices(&t);
    learn(&t);
    t.daemon.accept_anchor(t.source.public(), t.laptop.public(), message()).unwrap();
    t.daemon.remove("alex/laptop").unwrap();
    {
        let g = t.daemon.inner.lock().unwrap();
        assert!(!g.team.as_ref().unwrap().is_active(&t.laptop.public()));
        let persisted: TeamState = serde_json::from_str(&g.store.get("team").unwrap().unwrap()).unwrap();
        assert!(!persisted.is_active(&t.laptop.public()), "restarting cannot restore the revoked member");
        let pending = g.store.anchor_pending().unwrap();
        assert_eq!(pending.len(), 1, "the failed notice retains its payload for cleanup retry");
        assert!(pending[0].cancelled);
    }
    drop(db);
    drop(t);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn failed_drop_notice_cannot_restore_a_team_after_leaving() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let (dir, daemon) = runtime.block_on(async {
        let t = team(true);
        let (dir, _db) = fail_notices(&t);
        learn(&t);
        t.daemon.accept_anchor(t.source.public(), t.laptop.public(), message()).unwrap();
        t.daemon.leave(true).await.unwrap();
        // No further await: shutdown cancels the scheduled process restart before it runs.
        let g = t.daemon.inner.lock().unwrap();
        assert!(g.team.is_none());
        assert!(g.store.get("team").unwrap().is_none(), "restarting cannot rejoin the old team");
        assert!(g.store.anchor_pending().unwrap()[0].cancelled);
        (dir, Arc::downgrade(&t.daemon))
    });
    // The restart task owns the daemon's database; release it before Windows removes the files.
    drop(runtime);
    assert!(daemon.upgrade().is_none(), "runtime shutdown must release the daemon before cleanup");
    std::fs::remove_dir_all(dir).unwrap();
}

fn register_terminal(d: &Arc<Daemon>, name: &str) {
    d.register(
        Some(1),
        SessionReg {
            key: "cli:terminal".into(),
            agent: "cli".into(),
            cwd: "/".into(),
            agent_session_id: None,
            claude_dir: None,
            pid: None,
            tier: Tier::Pull,
            name: Some(name.into()),
        },
        GitInfo::default(),
    )
    .unwrap();
}

fn register_other_mailbox(d: &Arc<Daemon>) {
    d.register(
        Some(2),
        SessionReg {
            key: "cli:other".into(),
            agent: "cli".into(),
            cwd: "/".into(),
            agent_session_id: None,
            claude_dir: None,
            pid: None,
            tier: Tier::Pull,
            name: Some("other".into()),
        },
        GitInfo::default(),
    )
    .unwrap();
}

#[tokio::test]
async fn notices_created_before_the_first_terminal_registration_reach_its_suffixed_name() {
    let t = team(true);
    learn(&t);
    let msg = message();
    t.daemon.accept_anchor(t.source.public(), t.laptop.public(), msg.clone()).unwrap();
    t.daemon.forward_done(&t.laptop.public(), &msg.id, "refused", "mailbox removed").unwrap();
    remember(&t.daemon, "terminal-2", true);
    {
        let g = t.daemon.inner.lock().unwrap();
        let mut r = g.store.session_by_name("terminal-2").unwrap().unwrap();
        r.key = "cli:terminal".into();
        g.store.upsert_session(&r, &t.daemon.person).unwrap();
    }
    register_terminal(&t.daemon, "terminal-2");
    register_other_mailbox(&t.daemon);
    assert_eq!(t.daemon.inner.lock().unwrap().live["cli:terminal"].name, "terminal-2");
    assert!(t.daemon.inbox("cli:other".into(), 0, false).await.unwrap().messages.is_empty());
    let inbox = t.daemon.inbox("cli:terminal".into(), 0, false).await.unwrap();
    assert_eq!(inbox.messages.len(), 1);
    assert_eq!(inbox.messages[0].reply_to.as_deref(), Some(msg.id.as_str()));
    assert!(inbox.text.contains("mailbox removed"));
    assert!(t.daemon.inbox("cli:terminal".into(), 0, false).await.unwrap().messages.is_empty());
}

#[tokio::test]
async fn notices_created_after_a_terminal_rename_are_read_once_only_by_that_terminal_key() {
    let t = team(true);
    learn(&t);
    register_terminal(&t.daemon, "terminal");
    t.daemon
        .set_status("cli:terminal", None, Some("operations".into()), super::super::sessions::Rename::Explicit)
        .unwrap();
    register_other_mailbox(&t.daemon);
    let msg = message();
    t.daemon.accept_anchor(t.source.public(), t.laptop.public(), msg.clone()).unwrap();
    t.daemon.forward_done(&t.laptop.public(), &msg.id, "refused", "destination removed").unwrap();
    assert_eq!(t.daemon.inner.lock().unwrap().live["cli:terminal"].name, "operations");
    assert!(t.daemon.inbox("cli:other".into(), 0, false).await.unwrap().messages.is_empty());
    let peeked = t.daemon.inbox("cli:terminal".into(), 0, true).await.unwrap();
    assert_eq!(peeked.messages.len(), 1);
    let inbox = t.daemon.inbox("cli:terminal".into(), 0, false).await.unwrap();
    assert_eq!(inbox.messages.len(), 1);
    assert_eq!(inbox.messages[0].id, peeked.messages[0].id);
    assert_eq!(inbox.messages[0].reply_to.as_deref(), Some(msg.id.as_str()));
    assert!(inbox.text.contains("destination removed"));
    assert!(t.daemon.inbox("cli:terminal".into(), 0, false).await.unwrap().messages.is_empty());
}

#[test]
fn trust_that_stands_shows_before_there_is_an_anchor_to_follow() {
    let t = team(false);
    let d = &t.daemon;
    let status = |change: &dyn Fn(&mut TeamState)| {
        change(d.inner.lock().unwrap().team.as_mut().unwrap());
        d.team_info().unwrap().anchor
    };
    let none_yet = status(&|team| {
        team.anchors.clear();
        team.trust_anchor(&d.key, t.laptop.public()).unwrap();
    });
    assert_eq!(none_yet, ["anchor: follows laptop's choice (none yet)"]);
    let chosen = status(&|team| team.select_anchor(&t.laptop, Some(t.source.public())).unwrap());
    assert_eq!(chosen, [format!("anchor: cloud ({}), following laptop's choice", t.source.public())]);
    assert!(status(&|team| team.anchors.clear()).is_empty(), "nothing signed, nothing said");
}

/// What the person at the recipient makes of held mail reaches the sender's receipt, whichever of the anchor's word and
/// that machine's comes first.
#[test]
fn mail_held_for_approval_at_its_recipient_says_so_until_that_machine_says_what_came_of_it() {
    let t = team(false);
    let (anchor, laptop) = (t.source.public(), t.laptop.public());
    for (word, answer, settled) in [
        (Some("held"), super::super::mail::RELEASED, "accepted"),
        (Some("held"), super::super::mail::TURNED_DOWN, "rejected"),
        (None, super::super::mail::RELEASED, "accepted"),
        (None, super::super::mail::TURNED_DOWN, "rejected"),
    ] {
        let msg = message();
        let stage = || {
            let g = t.daemon.inner.lock().unwrap();
            g.store.delivery_status("cli:terminal", std::slice::from_ref(&msg.id)).unwrap()[0]["stage"].clone()
        };
        {
            let g = t.daemon.inner.lock().unwrap();
            g.store.record_sent("cli:terminal", &msg, "alex/inbox@laptop", "queued").unwrap();
            g.store.outbox_add(&laptop.to_string(), &msg, None).unwrap();
        }
        t.daemon.anchor_stored(&anchor, &laptop, &msg.id).unwrap();
        assert_eq!(stage(), "anchored");
        if let Some(word) = word {
            assert!(t.daemon.anchor_record_result(&anchor, &laptop, &msg.id, word).unwrap());
            assert_eq!(stage(), "held");
        }
        t.daemon.acked(&laptop, &msg.id, answer, "", None, false);
        assert_eq!(stage(), settled, "{word:?} {answer}");
        // The anchor's word, late.
        assert!(!t.daemon.anchor_record_result(&anchor, &laptop, &msg.id, "held").unwrap());
        assert_eq!(stage(), settled, "{word:?} {answer}");
    }
}

/// The sender's registration makes a tick, which can hand its message to the anchor before the send itself does: the
/// receipt says it is stored all the same, whether the anchor has answered by then or not.
#[tokio::test]
async fn a_send_says_stored_when_a_tick_handed_its_message_over_first() {
    let t = team(false);
    let (anchor, laptop) = (t.source.public(), t.laptop.public());
    {
        let mut g = t.daemon.inner.lock().unwrap();
        let state = g.team.as_mut().unwrap();
        for key in [&t.daemon.key, &t.source, &t.laptop] {
            state.select_anchor(key, Some(anchor)).unwrap();
        }
    }
    let bind = async |key: &SecretKey| {
        let ends = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal).secret_key(key.clone());
        ends.bind_addr("127.0.0.1:0").unwrap().alpns(vec![crate::net::ALPN.to_vec()]).bind().await.unwrap()
    };
    let (endpoint, other) = (bind(&t.daemon.key).await, bind(&t.source).await);
    let net = Net::isolated(&t.daemon, endpoint.clone());
    let (mut frames, _connection) = net.test_connect(&other, advertised(laptop, &["inbox"]).presence).await;
    // (Questions about one it took before go there too.)
    let offers = |frames: &mut tokio::sync::mpsc::Receiver<Wire>| -> Vec<String> {
        let sent = std::iter::from_fn(|| frames.try_recv().ok());
        sent.filter_map(|w| if let Wire::Anchor { msg, .. } = w { Some(msg.id) } else { None }).collect()
    };
    for answered_first in [false, true] {
        let msg = message();
        t.daemon.inner.lock().unwrap().store.outbox_add(&laptop.to_string(), &msg, None).unwrap();
        t.daemon.anchor_flush(&net).unwrap();
        assert_eq!(offers(&mut frames), std::slice::from_ref(&msg.id));
        let stored = Wire::Anchored { target: laptop, id: msg.id.clone(), state: "stored".into(), note: String::new() };
        let said = if answered_first {
            net.test_receive(anchor, stored).await;
            net.send_anchor(laptop, "laptop", &msg).await
        } else {
            tokio::join!(net.send_anchor(laptop, "laptop", &msg), net.test_receive(anchor, stored)).0
        };
        let (state, note) = said.expect("an answer");
        assert_eq!(
            (state.as_str(), note.as_str()),
            ("stored", "stored on cloud, your anchor; it goes to laptop once that is online")
        );
        assert!(offers(&mut frames).is_empty(), "offered once");
    }
    // One it doesn't take stays here, and the receipt says why.
    let msg = message();
    t.daemon.inner.lock().unwrap().store.outbox_add(&laptop.to_string(), &msg, None).unwrap();
    let full =
        Wire::Anchored { target: laptop, id: msg.id.clone(), state: "retry".into(), note: "anchor is full".into() };
    let (state, note) =
        tokio::join!(net.send_anchor(laptop, "laptop", &msg), net.test_receive(anchor, full)).0.expect("an answer");
    assert!(state == "queued" && note.contains("didn't take it") && note.contains("anchor is full"), "{state}: {note}");
    endpoint.close().await;
    other.close().await;
}

#[tokio::test]
async fn a_send_from_the_anchor_itself_says_stored_when_a_tick_kept_its_message_first() {
    let t = team(true);
    learn(&t);
    let laptop = t.laptop.public();
    let ends = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal).secret_key(t.daemon.key.clone());
    let endpoint = ends.bind_addr("127.0.0.1:0").unwrap().bind().await.unwrap();
    let net = Net::isolated(&t.daemon, endpoint.clone());
    for ticked in [true, false] {
        let msg = message();
        t.daemon.inner.lock().unwrap().store.outbox_add(&laptop.to_string(), &msg, None).unwrap();
        if ticked {
            t.daemon.anchor_flush(&net).unwrap();
        }
        let (state, note) = net.send_anchor(laptop, "laptop", &msg).await.expect("an answer");
        let want = ("stored", "stored here, your anchor; it goes to laptop once that is online");
        assert_eq!((state.as_str(), note.as_str()), want, "{ticked}");
        let g = t.daemon.inner.lock().unwrap();
        assert!(g.store.anchor_pending_meta().unwrap().iter().any(|held| held.id == msg.id));
    }
    endpoint.close().await;
}
