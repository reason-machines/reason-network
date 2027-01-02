//! Team membership and the network: create, join, invite, remove, leave; and what the network layer asks of us.

use super::{
    Daemon, Inner,
    door::{Joiner, Said},
    log,
};
use crate::{
    CLI,
    config::Config,
    invite,
    net::{self, JoinRequest, Net, Remote, Wire},
    proof,
    proto::*,
    team::{self, TeamState, Ticket},
    util,
};
use anyhow::{Result, anyhow, bail};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayUrl};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, collections::HashSet, sync::Arc, time::Duration};

/// A four-word code made here, kept only here, under `OPEN_CODE` and its meeting point.
#[derive(Serialize, Deserialize)]
pub struct OpenCode {
    pub words: String,
    /// The secret of the invite it stands for.
    pub secret: String,
    expires: i64,
    /// How many more joiners may be answered that don't turn out to know the words.
    tries: u8,
    /// Set by `take_try`: there was one left to take.
    #[serde(skip)]
    pub tries_left: bool,
}

const OPEN_CODE: &str = "open-code:";
/// Set once `end_searchable_codes` has run.
const CODES_ENDED: &str = "searchable-codes-ended";

fn is_private(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        std::net::IpAddr::V6(v6) => (v6.segments()[0] & 0xfe00) == 0xfc00,
    }
}

/// Where the store keeps the name of the team this machine was removed from, until it is in one again.
const REMOVED_FROM: &str = "removed_from";
/// …and that its person was told. (It starts with that key, so both go together.)
const REMOVED_TOLD: &str = "removed_from:told";
/// How the sentence that says so starts.
pub const REMOVED: &str = "This computer was removed from ";

/// Says that a teammate removed this machine from its team, if one did and it is in none since.
fn removed_from(store: &crate::store::Store) -> Option<String> {
    let team = store.get(REMOVED_FROM).ok().flatten()?;
    // A teammate chose the name.
    let team = crate::render::quoted(&team, team::SHOWN_NAME).map_or("its team".into(), |n| format!("the team {n}"));
    Some(format!("{REMOVED}{team}."))
}

/// Where this machine keeps that its team is a workspace's network: the team's id and the workspace's. Goes with the team
/// (`save_team` drops what starts with "team").
const WORKSPACE: &str = "team-workspace";
/// A colleague's proof is one their Reason CLI got to join with, not an old one.
const FRESH_SECS: i64 = 3600;

/// Why a joiner wasn't let in.
pub enum Refused {
    /// What it showed doesn't let it in here.
    No(anyhow::Error),
    /// The person asked said no.
    Never(anyhow::Error),
    /// Nobody said yes here: another machine's person may.
    Later(anyhow::Error),
}

/// Who a joiner is: its sign-in proof, if it has one, and its name and computer. Signed in to Reason, the name is the
/// one Reason gave. (Expiry doesn't decide who joins: peers don't check it.)
fn named(joiner: EndpointId, req: &JoinRequest) -> Result<(Option<proof::Proof>, String, String)> {
    let proof = req.proof.as_deref().map(|p| proof::verify_ignoring_expiry(p, &joiner)).transpose()?;
    let person = proof.as_ref().map_or_else(|| util::slug(&req.person), |p| p.name.clone());
    let machine = util::slug(&req.machine);
    if person.is_empty() || machine.is_empty() {
        bail!("a name needs letters or digits");
    }
    Ok((proof, person, machine))
}

impl Daemon {
    pub fn team_state(&self) -> Option<TeamState> {
        self.inner.lock().unwrap().team.clone()
    }

    pub fn team_id(&self) -> Option<String> {
        self.inner.lock().unwrap().team.as_ref().map(|t| t.id.clone())
    }

    pub fn is_member(&self, id: &EndpointId) -> bool {
        self.inner.lock().unwrap().team.as_ref().is_some_and(|t| t.is_active(id))
    }

    /// Teammates' machines to stay connected to.
    pub fn peer_ids(&self) -> Vec<EndpointId> {
        let me = self.key.public();
        let g = self.inner.lock().unwrap();
        g.team.as_ref().map(|t| t.active().map(|m| m.endpoint).filter(|e| *e != me).collect()).unwrap_or_default()
    }

    /// The machines whose ids the debug log shows (in part): this one and its team's. Any other id is left out.
    pub(super) fn known_to_debug_log(&self, team: Option<&TeamState>) {
        if !self.cfg.debug_log {
            return;
        }
        let mut ids = vec![self.key.public()];
        ids.extend(team.into_iter().flat_map(|t| t.members.values().map(|m| m.body.endpoint)));
        crate::debuglog::know(&ids);
    }

    fn save_team(&self, g: &Inner) -> Result<()> {
        self.known_to_debug_log(g.team.as_ref());
        match &g.team {
            Some(t) => {
                g.store.delete_prefix(REMOVED_FROM)?;
                g.store.set("team", &serde_json::to_string(t)?)
            }
            None => g.store.delete_prefix("team"),
        }
    }

    /// The network again, on the way to the relays that gets through now (see `net::route_loop`), if `net` is still
    /// the one running: not if it was replaced or stopped meanwhile (a join under way).
    pub(crate) async fn restart_net(self: &Arc<Self>, net: &Arc<Net>) {
        let _one = self.net_lock.lock().await;
        if !self.net().is_some_and(|n| Arc::ptr_eq(&n, net)) {
            return;
        }
        if let Err(e) = self.start_net_now().await {
            log(&format!("network not started: {e:#}"));
        }
    }

    pub(super) async fn start_net(self: &Arc<Self>) -> Result<()> {
        let _one = self.net_lock.lock().await;
        self.start_net_now().await
    }

    /// Stops the network, if one runs (with `net_lock` held).
    async fn stop_net_now(&self) {
        let old = self.net.write().unwrap().take();
        if let Some(net) = old {
            net.shutdown().await;
        }
    }

    /// Starts the team's network in place of the one running, if any (with `net_lock` held). Invite codes made here
    /// that are still good are listened for on it.
    async fn start_net_now(self: &Arc<Self>) -> Result<()> {
        self.end_searchable_codes()?;
        let team = self.team_state().ok_or_else(|| anyhow!("not in a team"))?;
        self.stop_net_now().await;
        let relay = team.relay();
        let endpoint = net::bind(self.key.clone(), relay, self.cfg.lan(), self.cfg.port(), self.cfg.relay_tls).await?;
        // Last known presence of each machine, so `who --all` shows offline teammates after a restart.
        let mut remote = HashMap::new();
        {
            let g = self.inner.lock().unwrap();
            for m in team.active() {
                if let Some(rem) = g
                    .store
                    .get(&format!("presence:{}", m.endpoint))?
                    .and_then(|s| serde_json::from_str::<Remote>(&s).ok())
                {
                    remote.insert(m.endpoint, rem);
                }
            }
        }
        let net = Net::start(self, endpoint, relay, remote);
        log(&format!("team {} · machine {}", team.shown_name(), net.id().fmt_short()));
        *self.net.write().unwrap() = Some(net.clone());
        // Invite codes made here that are still good: listen for them again.
        let codes = self.inner.lock().unwrap().store.prefixed(OPEN_CODE)?;
        for (row, code) in codes {
            match serde_json::from_str::<OpenCode>(&code) {
                Ok(code) if team.invite_unused(&code.secret) => {
                    net.listen_invite(invite::meeting(&code.words), code.expires, relay, self.cfg.lan()).await?;
                }
                _ => self.inner.lock().unwrap().store.delete_prefix(&row)?,
            }
        }
        Ok(())
    }

    /// Once, after an upgrade from 0.12.21 or older: ends the unused one-time invites made here. Those were made from
    /// their four words, which anyone holding the team state could find by trying them all.
    fn end_searchable_codes(&self) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        if g.store.get(CODES_ENDED)?.is_some() {
            return Ok(());
        }
        if g.team.as_mut().is_some_and(|t| t.end_one_time_invites(&self.key)) {
            log("ended the one-time codes made here before this version: make new ones");
            self.save_team(&g)?;
        }
        g.store.delete_prefix("code:")?;
        g.store.set(CODES_ENDED, "1")
    }

    /// The code met at `meeting`, if it is open, for one try at it: saved as used before the caller answers, so neither a
    /// restart nor many joiners at once get more.
    pub fn take_try(&self, meeting: &EndpointId) -> Result<Option<OpenCode>> {
        self.count_tries(meeting, |code| {
            code.tries_left = code.tries > 0;
            code.tries = code.tries.saturating_sub(1);
        })
    }

    /// Gives back the try of a joiner that turned out to know the code.
    pub fn give_try_back(&self, meeting: &EndpointId) -> Result<()> {
        self.count_tries(meeting, |code| code.tries += 1).map(drop)
    }

    fn count_tries(&self, meeting: &EndpointId, count: impl FnOnce(&mut OpenCode)) -> Result<Option<OpenCode>> {
        let g = self.inner.lock().unwrap();
        let row = format!("{OPEN_CODE}{meeting}");
        let Some(code) = g.store.get(&row)? else { return Ok(None) };
        let mut code: OpenCode = serde_json::from_str(&code)?;
        count(&mut code);
        g.store.set(&row, &serde_json::to_string(&code)?)?;
        Ok(Some(code))
    }

    /// A code that was used, or expired: its words aren't kept.
    pub fn forget_code(&self, meeting: &EndpointId) {
        let _ = self.inner.lock().unwrap().store.delete_prefix(&format!("{OPEN_CODE}{meeting}"));
    }

    pub fn save_presence(&self, id: &EndpointId, rem: &Remote) {
        if let Err(e) = self.learn_mailboxes(id, &rem.presence) {
            log(&format!("remembering permanent mailboxes: {e:#}"));
        }
        if let Ok(s) = serde_json::to_string(rem) {
            let mut g = self.inner.lock().unwrap();
            let _ = g.store.set(&format!("presence:{id}"), &s);
            // A look, under the lock, on every presence through the unread mail from before notices (by its own index,
            // not all mail), and the team's presences once: only while some of it is unknown, which it stops being once
            // read or dropped.
            if g.sourceless
                && let Err(e) = self.find_sources(&mut g)
            {
                log(&format!("finding where mail from before notices came from: {e:#}"));
            }
        }
    }

    pub fn outbox_for(&self, id: &EndpointId) -> Vec<Message> {
        let (messages, expired) =
            self.inner.lock().unwrap().store.outbox_for(&id.to_string(), util::now_ms()).unwrap_or_default();
        if expired > 0 {
            self.usage.count("expired", Default::default(), expired as u64);
        }
        messages
    }

    /// `peer` answered for message `id`. True if that took it out of the outbox for that machine, or settled one that
    /// this person's anchor keeps for it: the machine has it, whatever the anchor says later.
    pub fn outbox_done(&self, peer: &EndpointId, id: &str, taken: bool, seen: bool, note: &str) -> bool {
        let done = {
            let store = &self.inner.lock().unwrap().store;
            store.outbox_done(&peer.to_string(), id, taken, seen, note).and_then(|done| {
                let anchored = !done && taken && store.anchor_direct_done(&peer.to_string(), id)?;
                Ok(done || anchored)
            })
        }
        .unwrap_or_else(|e| {
            log(&format!("confirming sent mail: {e:#}"));
            false
        });
        if done {
            self.usage.stage(id, if taken { "accepted" } else { "rejected" });
        }
        done
    }

    /// Takes in a teammate's copy of the team state, passing it on if it taught us something.
    pub fn merge_state(self: &Arc<Self>, other: &TeamState) {
        let me = self.key.public();
        let (state, removed, gone, relay_changed) = {
            let mut g = self.inner.lock().unwrap();
            let Some(team) = g.team.as_mut() else { return };
            // Saying goodbye to it (`part_from_team`): nothing it says matters any more.
            if !team.is_active(&me) {
                return;
            }
            let relay = team.relay().map(str::to_string);
            let before: HashSet<EndpointId> = team.active().map(|m| m.endpoint).collect();
            match team.merge(other) {
                Ok(true) => {}
                Ok(false) => return,
                Err(e) => return log(&format!("ignoring team state: {e:#}")),
            }
            let after: HashSet<EndpointId> = team.active().map(|m| m.endpoint).collect();
            let state = team.clone();
            let relay_changed = state.relay() != relay.as_deref();
            let gone = !after.contains(&me);
            for id in before.difference(&after) {
                if let Err(e) = self.remove_anchor_machine(&g, id) {
                    log(&format!("removing anchor mail: {e:#}"));
                }
            }
            // Removed: what came with the news (a team link that replaced the one this machine knew, from a teammate
            // on an older build) is never written here, not even to the database's log.
            if !gone {
                let _ = self.save_team(&g);
            }
            (state, before.difference(&after).copied().collect::<Vec<_>>(), gone, relay_changed)
        };
        if let Some(net) = self.net() {
            net.broadcast(&Wire::State { state: Box::new(state) });
            for id in &removed {
                net.disconnect(id);
            }
            net.dial_now();
        }
        if gone {
            log("this machine was removed from the team");
            let mut g = self.inner.lock().unwrap();
            // The person is told by the daemon that starts next: what this one starts may end with it.
            if let Some(team) = g.team.take().filter(|_| removed.contains(&me)) {
                let _ =
                    g.store.delete_prefix(REMOVED_FROM).and_then(|()| g.store.set(REMOVED_FROM, &team.shown_name()));
            }
            let _ = self.save_team(&g);
            let _ = g.store.delete_prefix("presence:");
            let _ = g.store.scrub();
            drop(g);
            self.restart_soon();
        } else if relay_changed {
            log("the team's relay changed; restarting to use it");
            self.restart_soon();
        } else {
            self.restart_if_renamed();
        }
    }

    /// Tells the person, once, that a teammate removed this machine from its team (see `merge_state`). `team` says it
    /// too, until the machine is in a team again: what is shown once can be missed.
    pub(super) fn tell_removed(&self) {
        let g = self.inner.lock().unwrap();
        let Some(removed) = removed_from(&g.store) else { return };
        // Not told if that can't be written down: it would be told at every start.
        if matches!(g.store.get(REMOVED_TOLD), Ok(None)) && g.store.set(REMOVED_TOLD, "").is_ok() {
            super::notify::tell(format!("{removed} Its agents can't message teammates until it joins again."));
        }
    }

    /// Restarts if the team calls this machine by another name than the one it runs under: teammates go by the
    /// roster's name, and refuse its mail under another. A merge can do that, and so can letting in a computer signed
    /// in under this machine's name (`invite --me` on one that never signed in).
    pub fn restart_if_renamed(self: &Arc<Self>) {
        let me = self.key.public();
        let g = self.inner.lock().unwrap();
        if g.team.as_ref().and_then(|t| t.member(&me)).is_some_and(|m| m.person != self.person) {
            drop(g);
            log("this machine goes by another name in the team now; restarting to use it");
            self.restart_soon();
        }
    }

    /// Lets a joiner in, once this machine's person says yes if they have to be asked (see `must_ask`), waiting up to
    /// `patience` for that. Else says why not, and whether another machine may still let it in. `by_code`: it showed that
    /// it knows a four-word code, which gives the secret in `req`.
    pub async fn let_in(
        self: &Arc<Self>,
        joiner: EndpointId,
        req: &JoinRequest,
        by_code: bool,
        patience: Duration,
    ) -> Result<(TeamState, bool), Refused> {
        if let Some(who) = self.must_ask(joiner, req, by_code).map_err(Refused::No)? {
            match self.at_the_door(joiner, &who, patience).await {
                Said::Yes => {}
                Said::No => return Err(Refused::Never(anyhow!("{} said no to letting you in", self.person))),
                Said::Nothing(why) => return Err(Refused::Later(anyhow!(why))),
            }
        }
        // Checked again in full: the team can have changed while the question was up.
        self.redeem(joiner, req).map_err(Refused::No)
    }

    /// Who this machine's person has to say yes to before `joiner` is let in; none for one that needs
    /// no yes: another computer of an account in the team, a colleague (see there), one that is in already, under its
    /// name, or one with the long form of a one-time invite made here (a secret nobody can guess, good for one; the four
    /// words are read out and typed, so they do ask).
    /// Fails if the invite doesn't let it in at all: then nobody is asked.
    pub(super) fn must_ask(&self, joiner: EndpointId, req: &JoinRequest, by_code: bool) -> Result<Option<Joiner>> {
        let (proof, person, machine) = named(joiner, req)?;
        let g = self.inner.lock().unwrap();
        let team = self.team_for(g.team.as_ref(), req)?;
        let me = self.key.public();
        if team.admits(&me, &req.secret, &person, joiner, proof.as_ref(), req.owner_only)?.is_none() {
            return Ok(None);
        }
        let known = proof.as_ref().is_some_and(|p| team.same_account(&person, p, &joiner))
            || proof.as_ref().is_some_and(|p| self.colleague(&g, team, p, &joiner))
            || team.is_active(&joiner) && team.member(&joiner).is_some_and(|m| m.person == person)
            || !by_code && team.one_time_by(&req.secret) == Some(me);
        // Never the proof's own: until 2026-12-25 those carried whatever email the account had, confirmed or not.
        let introduced = |p: proof::Proof| proof::introduced(req.introduction.as_deref()?, &joiner, &p.sub);
        let email = proof.map(|p| introduced(p).unwrap_or_default());
        Ok((!known).then_some(Joiner { person, machine, email, by_code }))
    }

    /// Whether the joiner with proof `p` is a colleague: this team is their workspace's network, and Reason just said they
    /// are a member there with a verified email at its company. Which workspace's network this is comes from this
    /// machine's own Reason CLI (`attach_proof`), never from a proof: Reason's server can't let anyone into another team
    /// by signing one. Not one whose machine or account was in the team and is out: who left may still have a proof.
    fn colleague(&self, g: &Inner, team: &TeamState, p: &proof::Proof, joiner: &EndpointId) -> bool {
        let ours =
            g.store.get(WORKSPACE).ok().flatten().and_then(|v| serde_json::from_str::<(String, String)>(&v).ok());
        let now = util::now_ms() / 1000;
        p.workspace.as_ref().is_some_and(|w| ours == Some((team.id.clone(), w.clone())))
            && p.iat > now - FRESH_SECS
            && p.exp > now
            && !team.was_in(joiner, &p.sub)
    }

    /// The team a joiner asks for, if it is this machine's.
    fn team_for<'a>(&self, team: Option<&'a TeamState>, req: &JoinRequest) -> Result<&'a TeamState> {
        let team = team.ok_or_else(|| anyhow!("this machine is not in a team any more"))?;
        if !req.team.is_empty() && req.team != team.id {
            bail!("this invite is for a different team");
        }
        Ok(team)
    }

    /// Someone presented an invite (on the join protocol).
    /// Also says whether the joiner got in now (false: a retry by one already in, which signs nothing).
    fn redeem(self: &Arc<Self>, joiner: EndpointId, req: &JoinRequest) -> Result<(TeamState, bool)> {
        let (proof, person, machine) = named(joiner, req)?;
        let state = {
            let mut g = self.inner.lock().unwrap();
            self.team_for(g.team.as_ref(), req)?;
            let team = g.team.as_mut().expect("just looked");
            let new = team.redeem(&self.key, &req.secret, &person, joiner, proof.as_ref(), req.owner_only)?;
            if new {
                if let Some(p) = &req.proof {
                    team.attest(&joiner, p);
                }
                team.put_member(&self.key, joiner, &person, &machine, true);
            }
            let state = team.clone();
            self.save_team(&g)?;
            (state, new)
        };
        self.yes_used(&joiner);
        if let Some(net) = self.net() {
            net.broadcast(&Wire::State { state: Box::new(state.0.clone()) });
            net.dial_now();
        }
        Ok(state)
    }

    /// Starts a team, with its own relay from the first moment if `relay` is given.
    pub(super) async fn create_team(
        self: &Arc<Self>,
        name: &str,
        person: &str,
        relay: Option<String>,
        proof: Option<String>,
    ) -> Result<TeamInfo> {
        if let Some(t) = self.team_state() {
            bail!("already in team '{}'; run `{CLI} leave` first", t.shown_name());
        }
        let checked = proof.as_deref().map(|p| proof::verify(p, &self.key.public())).transpose()?;
        let name = name.trim();
        let person = checked.map_or_else(|| util::slug(person), |p| p.name);
        if name.is_empty() || person.is_empty() {
            bail!("the team and your name need letters or digits");
        }
        let mut state = TeamState::found(name, &person, &self.machine, &self.key);
        if let Some(p) = &proof {
            state.attest(&self.key.public(), p);
        }
        if let Some(u) = &relay {
            net::check_relay(self.key.clone(), u, self.cfg.relay_tls).await?;
            state.set_relay(&self.key, relay.clone());
        }
        {
            let mut g = self.inner.lock().unwrap();
            g.team = Some(state);
            self.save_team(&g)?;
        }
        self.become_person(&person)?;
        self.restart_soon();
        Ok(TeamInfo {
            id: self.team_id().unwrap_or_default(),
            name: name.into(),
            team_name: name.into(),
            relay,
            relay_connected: None,
            person,
            machine: self.machine.clone(),
            machines: Vec::new(),
            features: vec![crate::files::FEATURE.into(), "usage-v1".into(), "workspace-v1".into()],
            anchor: Vec::new(),
            messages: Vec::new(),
            udp: None,
        })
    }

    /// Joins with an invite code (`plum-tiger-lake-orbit`) or a team link (`rn1-…`, or an older `tincan1…`). `switch`:
    /// from the team this machine is in, which it leaves only once the new one has let it in.
    pub(super) async fn join_team(
        self: &Arc<Self>,
        invite_text: &str,
        person: &str,
        proof: Option<String>,
        introduction: Option<String>,
        switch: bool,
    ) -> Result<TeamInfo> {
        // A proof that doesn't verify here won't anywhere: say so before leaving anything.
        let checked = proof.as_deref().map(|p| proof::verify(p, &self.key.public())).transpose()?;
        sign_in_needs_a_link(invite_text, proof.as_deref())?;
        let person = checked.map_or_else(|| person.to_string(), |p| p.name);
        let mut joined = self.joining.lock().await;
        let mut old = false;
        if let Some(t) = self.team_state() {
            // The client that asked first had stopped waiting, and asks again.
            if Ticket::decode(invite_text).is_ok_and(|link| link.team == t.id) && *joined {
                return self.team_info();
            }
            let me = self.key.public();
            let mut others: Vec<String> = t.active().filter(|m| m.endpoint != me).map(|m| m.person.clone()).collect();
            others.dedup();
            if !others.is_empty() && !switch {
                bail!(
                    "already in team '{}' (with {}). To leave it for this one, add --switch",
                    t.shown_name(),
                    others.join(", ")
                );
            }
            // It stays until the join succeeds.
            old = true;
            let _one = self.net_lock.lock().await;
            self.stop_net_now().await;
        }
        let res = self.join_with(invite_text, &person, proof, introduction).await;
        if let Err(e) = &res {
            log(&format!("couldn't join: {e:#}"));
            if old {
                let _ = self.start_net().await;
            }
        }
        *joined = res.is_ok();
        res
    }

    async fn join_with(
        self: &Arc<Self>,
        invite_text: &str,
        person: &str,
        proof: Option<String>,
        introduction: Option<String>,
    ) -> Result<TeamInfo> {
        let person = util::slug(person);
        if person.is_empty() {
            bail!("your name needs letters or digits");
        }
        // A code says where to meet the inviting machine; a ticket lists machines.
        let code = invite::normalize(invite_text);
        let (team, secret, relay, peers) = match &code {
            Some(_) => Default::default(),
            None if Ticket::is_ticket(invite_text) => {
                let t = Ticket::decode(invite_text)?;
                let addrs = t.addrs();
                (t.team, t.secret, t.relay, addrs)
            }
            None => bail!("that's not an invite code (four words, like plum-tiger-lake-orbit)"),
        };
        let (endpoint, relays) =
            net::bind_settled(self.key.clone(), relay.as_deref(), self.cfg.lan(), self.cfg.relay_tls).await?;
        let req = JoinRequest {
            team: team.clone(),
            secret,
            person: person.clone(),
            machine: self.machine.clone(),
            proof: proof.clone(),
            // Good only with a proof (and too long for a code's request, which has none).
            introduction: introduction.filter(|_| proof.is_some()),
            owner_only: proof.is_some(),
            waits: true,
        };
        let res = match &code {
            Some(code) => {
                let at = EndpointAddr::new(invite::meeting(code).public());
                net::join_by_code(&endpoint, &relays, at, code, &req).await
            }
            None => join_by_link(&endpoint, &relays, &peers, req).await,
        };
        endpoint.close().await;
        let (state, by) = res?;
        let mut state = TeamState::verified(&state)?;
        let who =
            state.member(&by).map_or_else(|| by.fmt_short().to_string(), |m| format!("{} on {}", m.person, m.machine));
        let me = self.key.public();
        // A ticket names the team; a code can't (whoever answers knows the code, so could make up a team), which is why a sign-in joins only with a link.
        if (!team.is_empty() && state.id != team) || !state.is_active(&me) {
            bail!("the team did not add this machine");
        }
        // An inviting machine from before sign-in proofs passes ours over: it goes out with this machine's state.
        if let Some(p) = &proof {
            state.attest(&me, p);
        }
        // A machine that signed in before goes by that name, also when it asks for another without signing in.
        let person = state.member(&me).map_or(person, |m| m.person);
        log(&format!("joined team {} as {person}: let in by {who}", state.shown_name()));
        // Only the private own-machine code establishes routing trust. A public team link and a Reason proof don't.
        if code.is_some()
            && let Err(e) = state.trust_inviter(&self.key)
        {
            // It is in the team all the same: `anchor <machine> --trust` can still choose one.
            log(&format!("following the inviter's anchor choice: {e:#}"));
        }
        let info = TeamInfo {
            id: state.id.clone(),
            name: state.whole_name(),
            team_name: state.whole_name(),
            relay: state.meta.body.relay.clone(),
            relay_connected: None,
            person: person.clone(),
            machine: self.machine.clone(),
            machines: Vec::new(),
            features: vec![crate::files::FEATURE.into(), "usage-v1".into(), "workspace-v1".into()],
            anchor: state.anchor_following(&me).into_iter().collect(),
            messages: Vec::new(),
            udp: None,
        };
        // On disk first: whatever happens during the goodbye, this machine is in the new team.
        self.inner.lock().unwrap().store.set("team", &serde_json::to_string(&state)?)?;
        if !self.peer_ids().is_empty() && self.team_id().as_ref() != Some(&state.id) {
            self.part_from_team().await;
        }
        {
            let mut g = self.inner.lock().unwrap();
            g.team = Some(state);
            self.save_team(&g)?;
        }
        self.become_person(&person)?;
        self.restart_soon();
        Ok(info)
    }

    /// Attaches (or refreshes) this machine's Reason sign-in proof, for its teammates to check.
    /// `workspace`: the one whose network the team is, and that team's id (see `colleague`).
    pub(super) fn attach_proof(self: &Arc<Self>, jws: &str, workspace: Option<(&str, &str)>) -> Result<String> {
        let me = self.key.public();
        let p = proof::verify(jws, &me)?;
        let state = {
            let mut g = self.inner.lock().unwrap();
            let team = g.team.as_mut().ok_or_else(|| anyhow!("not in a team yet: run `{CLI}`"))?;
            // Under its key, a machine may sign in under the name in its entry.
            let person = team.member(&me).map(|m| m.person.clone()).unwrap_or_default();
            if p.name != person && team.entry(&me).is_none_or(|m| m.person != p.name) {
                bail!("this proof is for {}, but this machine is {person} in the team", p.name);
            }
            if workspace.is_some_and(|(_, id)| id != team.id) {
                bail!("this machine is in another team by now");
            }
            team.attest(&me, jws);
            let state = team.clone();
            self.save_team(&g)?;
            if let Some((workspace, _)) = workspace {
                g.store.set(WORKSPACE, &serde_json::to_string(&(&state.id, workspace))?)?;
            }
            state
        };
        if let Some(net) = self.net() {
            net.broadcast(&Wire::State { state: Box::new(state) });
        }
        self.restart_if_renamed();
        let days = (p.exp - util::now_ms() / 1000) / 86_400;
        Ok(format!("{} on {} is verified, for {days} more days.", p.name, self.machine))
    }

    fn become_person(&self, person: &str) -> Result<()> {
        let mut cfg =
            Config::load_strict().map_err(|e| anyhow!("fix {} first: {e}", crate::paths::config().display()))?;
        cfg.person = Some(person.to_string());
        cfg.save()
    }

    /// Makes an invite: a code (this machine listens for it until it is used or expires) and the equivalent
    /// long ticket (which any teammate's machine can redeem).
    pub(super) async fn invite(&self, me: bool, hours: u64) -> Result<InviteInfo> {
        // Made on the network that runs once a swap under way is done, and listened for there.
        let _one = self.net_lock.lock().await;
        let net =
            self.net().ok_or_else(|| anyhow!("not connected to a team yet (run `{CLI} init` or `{CLI} join`)"))?;
        net.online(Duration::from_secs(5)).await;
        let hours = hours.clamp(1, 24 * 30);
        let (state, ticket, code) = self.new_invite(hours, me)?;
        net.broadcast(&Wire::State { state: Box::new(state) });
        let ticket = ticket.encode();
        let Some(code) = code else {
            return Ok(InviteInfo { code: ticket.clone(), ticket, hours });
        };
        net.listen_invite(invite::meeting(&code.words), code.expires, None, self.cfg.lan()).await?;
        Ok(InviteInfo { code: code.words, ticket, hours })
    }

    /// Puts a one-time invite in the team state, and makes a four-word code for it, which only this machine knows.
    /// Finding the machine behind a code takes n0's address lookup: a team with its own relay gets none.
    pub(super) fn new_invite(&self, hours: u64, me: bool) -> Result<(TeamState, Ticket, Option<OpenCode>)> {
        let mut g = self.inner.lock().unwrap();
        let team = g.team.as_mut().ok_or_else(|| anyhow!("not in a team"))?;
        team.prune_invites();
        let secret = team::random_secret();
        crate::debuglog::hide_text(&secret);
        team.invite(&self.key, &secret, hours, me.then(|| self.person.clone()));
        let ticket = self.ticket(team, secret.clone());
        let state = team.clone();
        self.save_team(&g)?;
        if state.relay().is_some() {
            return Ok((state, ticket, None));
        }
        // Another code open here may meet at the same point: then other words.
        let (words, row) = loop {
            let words = invite::generate();
            let row = format!("{OPEN_CODE}{}", invite::meeting(&words).public());
            if g.store.get(&row)?.is_none() {
                break (words, row);
            }
        };
        let code =
            OpenCode { words, secret, expires: util::now_ms() + hours as i64 * 3_600_000, tries: 3, tries_left: true };
        g.store.set(&row, &serde_json::to_string(&code)?)?;
        Ok((state, ticket, Some(code)))
    }

    /// Puts this machine in a team with a four-word code open, for tests outside the daemon.
    #[cfg(test)]
    pub(crate) fn open_code(&self) -> String {
        self.team_up(iroh::SecretKey::generate().public());
        self.new_invite(1, false).unwrap().2.unwrap().words
    }

    /// A ticket for `secret`: this machine first, then a few teammates, so whoever is online can let them in.
    fn ticket(&self, team: &TeamState, secret: String) -> Ticket {
        let me = self.key.public();
        let online = |id: &EndpointId| self.net().is_some_and(|n| n.is_online(id));
        let mut others: Vec<EndpointId> = team.active().map(|m| m.endpoint).filter(|e| *e != me).collect();
        others.sort_by_key(|id| !online(id));
        let peers = std::iter::once(me).chain(others.into_iter().take(2)).collect();
        let here = self.net().map(|n| n.addr());
        Ticket {
            team: team.id.clone(),
            name: team.name().into(),
            secret,
            relay: team.relay().map(str::to_string),
            hint_relay: here.as_ref().and_then(|a| a.relay_urls().next().map(|u| u.to_string())),
            // Private addresses are what helps (same LAN, no internet); public ones are found anyway.
            hint_ips: here.map(|a| a.ip_addrs().filter(|s| is_private(s.ip())).copied().collect()).unwrap_or_default(),
            peers,
        }
    }

    /// The team link (`new`: replace it first, so the old one stops working).
    pub(super) async fn link(self: &Arc<Self>, new: bool) -> Result<LinkInfo> {
        if let Some(net) = self.net() {
            net.online(Duration::from_secs(5)).await;
        }
        let (state, made) = {
            let mut g = self.inner.lock().unwrap();
            let team = g.team.as_mut().ok_or_else(|| anyhow!("not in a team yet: run `{CLI}`"))?;
            // A link whose maker has left the team no longer lets anyone in, so it's replaced too. A damaged one is
            // not: that is said below.
            let damaged = team.link_secret().is_some_and(|s| !team::fits_a_link(s));
            let made = new || !damaged && !team.link_usable();
            if made {
                team.new_link(&self.key);
            }
            let state = team.clone();
            self.save_team(&g)?;
            (state, made)
        };
        if made && let Some(net) = self.net() {
            net.broadcast(&Wire::State { state: Box::new(state.clone()) });
        }
        let secret = state.link_secret().expect("just made").to_string();
        if !team::fits_a_link(&secret) {
            bail!(
                "the team's link is damaged (a machine in the team saved one that is no link): run `{CLI} link --new`"
            );
        }
        let ticket = self.ticket(&state, secret).encode();
        Ok(LinkInfo { team: state.whole_name(), url: crate::join_url(&ticket), ticket })
    }

    pub(super) fn team_info(&self) -> Result<TeamInfo> {
        let team = self.team_state().ok_or_else(|| {
            let how = format!("`{CLI} init <team>` or `{CLI} join <invite>`");
            match removed_from(&self.inner.lock().unwrap().store) {
                Some(removed) => anyhow!("not in a team any more: {how}. {removed}"),
                None => anyhow!("not in a team yet: {how}"),
            }
        })?;
        {
            let g = self.inner.lock().unwrap();
            let mut dims =
                crate::usage::Dimensions { bucket: crate::usage::number(g.live.len()).into(), ..Default::default() };
            self.usage.count("active_sessions", dims.clone(), 1);
            let families: std::collections::HashSet<_> =
                g.live.values().map(|l| crate::usage::family(&l.reg.agent)).collect();
            dims.bucket = crate::usage::number(families.len()).into();
            self.usage.count("agent_families", dims, 1);
        }
        let peers = crate::usage::Dimensions {
            bucket: crate::usage::number(
                self.net().map(|n| n.remotes().values().filter(|r| r.online).count()).unwrap_or(0),
            )
            .into(),
            ..Default::default()
        };
        self.usage.count("reachable_peers", peers, 1);
        Ok(TeamInfo {
            id: team.id.clone(),
            name: team.whole_name(),
            team_name: team.whole_name(),
            relay: team.meta.body.relay.clone(),
            relay_connected: self.net().map(|n| n.relay_connected()),
            person: self.name_in(&team),
            machine: self.machine.clone(),
            machines: self.machines(),
            features: vec![crate::files::FEATURE.into(), "usage-v1".into(), "workspace-v1".into()],
            anchor: self.anchor_status(),
            messages: self.inner.lock().unwrap().store.counts(util::now_ms()).unwrap_or_default(),
            udp: self.net().map(|n| n.udp()),
        })
    }

    /// The name this machine has in the team. Just joined, or renamed, the daemon goes by the one it started with until
    /// its restart, a moment later: who asks meanwhile (Reason's CLI, right after its join) hears the new one.
    fn name_in(&self, team: &TeamState) -> String {
        team.member(&self.key.public()).map_or_else(|| self.person.clone(), |m| m.person)
    }

    /// Every team machine with how it is reached; just this one when not in a team.
    pub(super) fn machines(&self) -> Vec<MachineInfo> {
        let me = self.key.public();
        let here = MachineInfo {
            person: self.person.clone(),
            machine: self.machine.clone(),
            endpoint: me.to_string(),
            is_me: true,
            online: true,
            link: None,
            rtt_ms: None,
            last_seen: None,
            verified: false,
            has_proof: false,
        };
        let (Some(team), net) = (self.team_state(), self.net()) else { return vec![here] };
        let here = MachineInfo { person: self.name_in(&team), ..here };
        let verified = team.verified_people();
        let remotes = net.as_ref().map(|n| n.remotes()).unwrap_or_default();
        let mut out =
            vec![MachineInfo { verified: verified.contains_key(&here.person), has_proof: team.has_proof(&me), ..here }];
        for m in team.active().filter(|m| m.endpoint != me) {
            let link = net.as_ref().and_then(|n| n.link_info(&m.endpoint));
            out.push(MachineInfo {
                person: m.person.clone(),
                machine: m.machine.clone(),
                endpoint: m.endpoint.to_string(),
                is_me: false,
                online: net.as_ref().is_some_and(|n| n.is_online(&m.endpoint)),
                link: link.as_ref().map(|l| if l.relay { "relay" } else { "direct" }.to_string()),
                rtt_ms: link.map(|l| l.rtt_ms),
                last_seen: remotes.get(&m.endpoint).map(|r| r.last_seen).filter(|t| *t > 0),
                verified: verified.contains_key(&m.person),
                has_proof: team.has_proof(&m.endpoint),
            });
        }
        out[1..].sort_by(|a, b| (&a.person, &a.machine).cmp(&(&b.person, &b.machine)));
        out
    }

    pub(super) fn remove(self: &Arc<Self>, who: &str) -> Result<String> {
        let me = self.key.public();
        let (state, removed) = {
            let mut g = self.inner.lock().unwrap();
            let team = g.team.as_mut().ok_or_else(|| anyhow!("not in a team"))?;
            // `person`, `person/machine`, a machine name, or the start of a machine's key. A
            // person's name means that person's machines, even if someone else's machine has it.
            let is_person = team.people().iter().any(|p| p == who);
            let hits: Vec<(EndpointId, String, String)> = team
                .active()
                .filter(|m| match who.split_once('/') {
                    Some((p, mach)) => m.person == p && m.machine == mach,
                    None if is_person => m.person == who,
                    None => m.machine == who || (who.len() >= 6 && m.endpoint.to_string().starts_with(who)),
                })
                .map(|m| (m.endpoint, m.person.clone(), m.machine.clone()))
                .collect();
            if hits.is_empty() {
                bail!("no person or machine called '{who}' in the team");
            }
            let people: HashSet<&String> = hits.iter().map(|h| &h.1).collect();
            if people.len() > 1 {
                let opts: Vec<String> = hits.iter().map(|h| format!("{}/{}", h.1, h.2)).collect();
                bail!("'{who}' matches machines of several people; say which: {}", opts.join(", "));
            }
            if hits.iter().any(|h| h.0 == me) {
                bail!("that includes this machine; use `{CLI} leave` instead");
            }
            for (id, person, machine) in &hits {
                team.put_member(&self.key, *id, person, machine, false);
            }
            // They knew the team link; make a new one.
            team.new_link(&self.key);
            let state = team.clone();
            for (id, ..) in &hits {
                if let Err(e) = self.remove_anchor_machine(&g, id) {
                    log(&format!("removing anchor mail: {e:#}"));
                }
            }
            self.save_team(&g)?;
            (state, hits)
        };
        if let Some(net) = self.net() {
            net.broadcast(&Wire::State { state: Box::new(state) });
            for (id, ..) in &removed {
                net.disconnect(id);
            }
        }
        // Removing the one that signed in can give this machine its name back.
        self.restart_if_renamed();
        let names: Vec<String> = removed.iter().map(|(_, p, m)| format!("{p} on {m}")).collect();
        Ok(format!("Removed {}. The team link changed too (`{CLI} link` shows the new one).", names.join(", ")))
    }

    pub(super) async fn leave(self: &Arc<Self>, force: bool) -> Result<String> {
        let anyone = self.net().is_some_and(|n| self.peer_ids().iter().any(|p| n.is_online(p)));
        if !anyone && !self.peer_ids().is_empty() && !force {
            bail!(
                "no teammate is online to hear that this machine left. Try again when one is, or use --force (they'll \
                 need to `{CLI} remove` it then)"
            );
        }
        let state = self.mark_left()?;
        if let Some(net) = self.net() {
            net.broadcast(&Wire::State { state: Box::new(state.clone()) });
            // Give the news a moment to reach teammates.
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
        {
            let mut g = self.inner.lock().unwrap();
            g.team = None;
            self.save_team(&g)?;
            if let Err(e) = self.remove_anchor_machine(&g, &self.key.public()) {
                log(&format!("removing anchor mail: {e:#}"));
            }
            g.store.delete_prefix("presence:")?;
        }
        self.restart_soon();
        Ok(format!("Left team {}.", state.shown_name()))
    }

    /// The team's state, with this machine out of it.
    fn mark_left(&self) -> Result<TeamState> {
        let mut g = self.inner.lock().unwrap();
        let team = g.team.as_mut().ok_or_else(|| anyhow!("not in a team"))?;
        team.put_member(&self.key, self.key.public(), &self.person, &self.machine, false);
        Ok(team.clone())
    }

    /// Leaves the team for the one that just let this machine in: connects to it once more to say so (the network was
    /// down while this machine asked). With nobody online to hear it, they remove this machine themselves.
    async fn part_from_team(self: &Arc<Self>) {
        let Ok(state) = self.mark_left() else { return };
        if let Err(e) = self.start_net().await {
            return log(&format!("couldn't tell the team this machine left: {e:#}"));
        }
        for _ in 0..50 {
            if self.net().is_some_and(|n| self.peer_ids().iter().any(|p| n.is_online(p))) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if let Some(net) = self.net() {
            net.broadcast(&Wire::State { state: Box::new(state) });
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
        let _one = self.net_lock.lock().await;
        self.stop_net_now().await;
        let g = self.inner.lock().unwrap();
        if let Err(e) = self.remove_anchor_machine(&g, &self.key.public()) {
            log(&format!("removing anchor mail: {e:#}"));
        }
        let _ = g.store.delete_prefix("presence:");
    }

    pub(super) async fn set_relay(self: &Arc<Self>, url: Option<String>) -> Result<String> {
        if let Some(u) = &url {
            net::check_relay(self.key.clone(), u, self.cfg.relay_tls).await?;
        }
        let state = {
            let mut g = self.inner.lock().unwrap();
            let team = g.team.as_mut().ok_or_else(|| anyhow!("not in a team"))?;
            team.set_relay(&self.key, url.clone());
            let state = team.clone();
            self.save_team(&g)?;
            state
        };
        let me = self.key.public();
        let online = |id: &EndpointId| self.net().is_some_and(|n| n.is_online(id));
        let away: Vec<String> = state
            .active()
            .filter(|m| m.endpoint != me && !online(&m.endpoint))
            .map(|m| format!("{}/{}", m.person, m.machine))
            .collect();
        if let Some(net) = self.net() {
            net.broadcast(&Wire::State { state: Box::new(state) });
            tokio::time::sleep(Duration::from_millis(800)).await;
        }
        self.restart_soon();
        let (now, cmd) = match &url {
            Some(u) => (format!("The team now uses relay {u}, and nothing of n0's."), format!("{CLI} relay {u}")),
            None => (
                format!("The team now uses relay {}.", crate::render::default_relays()),
                format!("{CLI} relay default"),
            ),
        };
        let mut out = format!("{now} Team links from before stop working: `{CLI} link` shows the new one.");
        // A machine that is off can't hear about it, and won't find the team where it looks when it's back.
        if !away.is_empty() {
            out += &format!(
                "\nOffline now: {}. When back, each needs `{cmd}` too, unless it already uses that relay.",
                away.join(", ")
            );
        }
        Ok(out)
    }
}

/// Asks the machines on a link to let us in.
async fn join_by_link(
    endpoint: &Endpoint,
    relays: &[RelayUrl],
    peers: &[EndpointAddr],
    req: JoinRequest,
) -> Result<(TeamState, EndpointId)> {
    // Another computer of an account that holds a name is best let in by one of that person's own machines, which
    // every build takes: ask for that first, and once more shortly if a machine on the link couldn't be reached (it
    // may be theirs, not found yet). Else any machine of this build lets it in on its proof, which builds before
    // proofs don't take.
    let same_account = |r: &Result<_>| matches!(r, Err(e) if e.to_string().contains(team::SAME_ACCOUNT));
    let mut tried = net::join(endpoint, relays, peers, &req).await;
    if same_account(&tried.result) && tried.unreachable {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let again = net::join(endpoint, relays, peers, &req).await;
        if again.result.is_ok() {
            tried = again;
        }
    }
    match tried.result {
        Err(e) if e.to_string().contains(team::SAME_ACCOUNT) => {
            let any = JoinRequest { owner_only: false, ..req };
            net::join(endpoint, relays, peers, &any).await.result.map_err(|again| if taken(&again) { e } else { again })
        }
        r => r,
    }
}

/// The name is someone else's in the team (as every build says it).
pub fn taken(e: &anyhow::Error) -> bool {
    e.to_string().contains("is already in this team")
}

/// A sign-in proof goes with a team link, never a four-word code: a code can't show the joiner which team answers it.
fn sign_in_needs_a_link(invite_text: &str, proof: Option<&str>) -> Result<()> {
    if proof.is_some() && invite::normalize(invite_text).is_some() {
        bail!("signing in joins a team with its link, not a four-word code: ask for the team link");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_removed_machine_says_so_until_it_is_in_a_team_again() {
        let d = super::super::test_daemon(crate::config::Config { person: Some("eve".into()), ..Default::default() });
        let said = || d.team_info().err().map(|e| e.to_string()).unwrap_or_default();
        assert!(said().starts_with("not in a team yet"), "{}", said());
        d.inner.lock().unwrap().store.set(REMOVED_FROM, "vi\"bes\nx").unwrap();
        assert!(said().starts_with("not in a team any more"), "{}", said());
        assert!(said().ends_with("This computer was removed from the team \"vi'bes x\"."), "{}", said());
        let mut g = d.inner.lock().unwrap();
        g.store.set(REMOVED_TOLD, "").unwrap();
        g.team = Some(TeamState::found("acme", &d.person, &d.machine, &d.key));
        d.save_team(&g).unwrap();
        assert_eq!(g.store.prefixed(REMOVED_FROM).unwrap(), [], "a later removal is told again");
        g.team = None;
        drop(g);
        assert!(said().starts_with("not in a team yet"), "{}", said());
    }

    #[test]
    fn remove_a_person_keeps_another_persons_machine_of_that_name() {
        let cfg = Config { person: Some("alex".into()), ..Default::default() };
        let d = Arc::new(super::super::test_daemon(cfg));
        let (bob, carol) = (iroh::SecretKey::generate(), iroh::SecretKey::generate());
        let mut team = TeamState::found("acme", "alex", &d.machine, &d.key);
        team.put_member(&d.key, bob.public(), "bob", "xps", true);
        // carol's machine is called "bob" (it was bob's old laptop).
        team.put_member(&d.key, carol.public(), "carol", "bob", true);
        d.inner.lock().unwrap().team = Some(team);

        let out = d.remove("bob").unwrap();
        assert!(out.starts_with("Removed bob on xps."), "{out}");
        let t = d.team_state().unwrap();
        assert!(!t.is_active(&bob.public()));
        assert!(t.is_active(&carol.public()));

        // carol's machine can still be removed by its full name.
        d.remove("carol/bob").unwrap();
        assert!(!d.team_state().unwrap().is_active(&carol.public()));
    }

    #[test]
    fn a_sign_in_never_joins_with_a_code() {
        let code = invite::generate();
        assert!(sign_in_needs_a_link(&code, Some("jws")).unwrap_err().to_string().contains("not a four-word code"));
        assert!(sign_in_needs_a_link(&code.replace('-', " "), Some("jws")).is_err());
        assert!(sign_in_needs_a_link(&code, None).is_ok(), "codes still work without signing in");
        assert!(sign_in_needs_a_link("https://reasonmachines.com/network/join/#rn1-AAAA", Some("jws")).is_ok());
    }

    #[tokio::test]
    async fn the_team_link_is_replaced_when_its_maker_has_left() {
        let founder = iroh::SecretKey::generate();
        let cfg = Config { person: Some("alice".into()), ..Default::default() };
        let d = Arc::new(super::super::test_daemon(cfg));
        let mut team = TeamState::found("acme", "alex", "mbp", &founder);
        team.put_member(&founder, d.key.public(), "alice", &d.machine, true);
        let first = team.link_secret().unwrap().to_string();
        // The founder made the team link and then left the team, as `leave` does.
        team.put_member(&founder, founder.public(), "alex", "mbp", false);
        d.inner.lock().unwrap().team = Some(team);

        let shown = Ticket::decode(&d.link(false).await.unwrap().ticket).unwrap();
        assert_ne!(shown.secret, first, "the dead link was shown");
        let req = JoinRequest {
            team: shown.team,
            secret: shown.secret.clone(),
            person: "sam".into(),
            machine: "nuc".into(),
            proof: None,
            introduction: None,
            owner_only: false,
            waits: true,
        };
        d.redeem(iroh::SecretKey::generate().public(), &req).unwrap();
        // A link that works is kept.
        assert_eq!(Ticket::decode(&d.link(false).await.unwrap().ticket).unwrap().secret, shown.secret);
    }

    #[tokio::test]
    async fn a_team_link_without_an_invite_that_works_is_replaced() {
        let secret = |d: &Daemon| d.team_state().unwrap().link_secret().unwrap().to_string();
        // Its invite isn't in what this machine has of the team.
        let (d, team) = in_a_team();
        d.inner.lock().unwrap().team.as_mut().unwrap().invites.clear();
        d.link(false).await.unwrap();
        assert_ne!(secret(&d), team.link_secret().unwrap());
        // Its invite has expired.
        let (d, team) = in_a_team();
        {
            let mut g = d.inner.lock().unwrap();
            let invites = &mut g.team.as_mut().unwrap().invites;
            invites.values_mut().for_each(|i| i.body.expires = crate::util::now_ms() - 1);
        }
        d.link(false).await.unwrap();
        assert_ne!(secret(&d), team.link_secret().unwrap());
    }

    /// A daemon in a team of its own.
    fn in_a_team() -> (Arc<Daemon>, TeamState) {
        let cfg = Config { person: Some("alex".into()), ..Default::default() };
        let d = Arc::new(super::super::test_daemon(cfg));
        let team = TeamState::found("acme", &d.person, &d.machine, &d.key);
        d.inner.lock().unwrap().team = Some(team.clone());
        (d, team)
    }

    #[tokio::test]
    async fn a_relay_setting_that_is_no_address_is_kept_shown_in_one_line_and_not_used() {
        let (d, team) = in_a_team();
        let secret = team.link_secret().unwrap().to_string();
        // Any member's machine can sign any text as the team's relay.
        let odd = "x\x1b]52;c;aGk=\x07\nteam other · relay: https://evil.example";
        let mut theirs = team.clone();
        theirs.set_relay(&d.key, Some(odd.into()));
        let merged = {
            let mut g = d.inner.lock().unwrap();
            let team = g.team.as_mut().unwrap();
            assert!(team.merge(&theirs).unwrap());
            team.clone()
        };
        // Kept as signed, so every build has the same team state.
        assert_eq!(merged.meta.body.relay.as_deref(), Some(odd));
        // A link made here sends nobody to it, and the team is shown on the default relays, in one line.
        assert_eq!(d.ticket(&merged, secret.clone()).relay, None);
        let shown = crate::render::team(&d.team_info().unwrap());
        let first = "team acme · relay: Reason's (the default), as the team's own \
                     (\"x ]52;c;aGk= team other · relay: https://evil.example\") is not a relay address\n";
        assert!(shown.starts_with(first), "{shown:?}");
        assert!(!shown.contains(|c: char| c.is_control() && c != '\n'), "{shown:?}");
        // One that is an address is used as before.
        theirs.set_relay(&d.key, Some("https://relay.example.com".into()));
        let mut merged = merged;
        merged.merge(&theirs).unwrap();
        assert_eq!(d.ticket(&merged, secret).relay.as_deref(), Some("https://relay.example.com"));
    }

    /// An address of a scheme no relay has is one a team could set before, and it is taken as before.
    #[tokio::test]
    async fn a_relay_address_of_an_odd_scheme_starts_the_network_and_shows_in_one_line() {
        let cfg = Config { person: Some("alex".into()), lan: false, ..Default::default() };
        let d = Arc::new(super::super::test_daemon(cfg));
        let mut team = TeamState::found("acme", &d.person, &d.machine, &d.key);
        team.set_relay(&d.key, Some("x:y".into()));
        assert_eq!(team.relay(), Some("x:y"));
        d.inner.lock().unwrap().team = Some(team);
        tokio::time::timeout(Duration::from_secs(60), d.start_net()).await.expect("started in time").unwrap();
        let shown = crate::render::team(&d.team_info().unwrap());
        assert!(shown.starts_with("team acme · relay: x:y\n"), "{shown:?}");
        d.net().unwrap().shutdown().await;
    }

    #[tokio::test]
    async fn only_an_address_is_taken_as_a_relay() {
        for bad in ["x", "relay.example.com", ""] {
            let e = net::relays_for(Some(bad)).await.unwrap_err().to_string();
            assert!(e.starts_with("not a relay url: "), "{bad}: {e}");
        }
        let e = net::relays_for(Some("x\x1b[2J\ny")).await.unwrap_err().to_string();
        assert_eq!(e, "not a relay url: x [2J y (expected e.g. https://relay.example.com)");
        for good in ["https://relay.example.com", "http://10.0.0.5:3340"] {
            assert_eq!(net::relays_for(Some(good)).await.unwrap().len(), 1, "{good}");
        }
    }

    #[tokio::test]
    async fn a_team_link_that_is_no_link_is_an_error_until_it_is_replaced() {
        let (d, team) = in_a_team();
        let mut theirs = team.clone();
        let ts = theirs.link.as_ref().unwrap().body.ts + 1;
        theirs.link = Some(team::Signed::new(team::Link { secret: "zz".into(), ts }, &d.key, &team.id, "link"));
        assert!(d.inner.lock().unwrap().team.as_mut().unwrap().merge(&theirs).unwrap());
        let e = d.link(false).await.unwrap_err().to_string();
        assert!(e.contains("link --new"), "{e}");
        let fresh = d.link(true).await.unwrap().ticket;
        assert_eq!(d.link(false).await.unwrap().ticket, fresh);
    }

    #[tokio::test]
    async fn a_machine_whose_name_changes_restarts_to_use_it() {
        let cfg = Config { person: Some("sam".into()), ..Default::default() };
        let d = Arc::new(super::super::test_daemon(cfg));
        let [fred, bob, sam] = [(); 3].map(|_| iroh::SecretKey::generate());
        let mut team = TeamState::found("acme", "fred", "box", &fred);
        team.put_member(&fred, d.key.public(), "sam", &d.machine, true);
        d.inner.lock().unwrap().team = Some(team.clone());
        // The restart is a task that waits first: this test ends before it runs.
        let restarts = || tokio::runtime::Handle::current().metrics().num_alive_tasks();
        team.put_member(&fred, bob.public(), "bob", "xps", true);
        d.merge_state(&team);
        assert!(d.is_member(&bob.public()));
        assert_eq!(restarts(), 0, "news of others restarts nothing");
        // Someone signed in as sam, let in at the same moment, holds the name.
        team.attest(&sam.public(), &crate::proof::tests::proof("u_sam", "sam", &sam.public()));
        team.put_member(&fred, sam.public(), "sam", "mbp", true);
        d.merge_state(&team);
        let name = d.team_state().unwrap().member(&d.key.public()).unwrap().person;
        assert_ne!(name, d.person);
        assert_eq!(restarts(), 1);
        let info = d.team_info().unwrap();
        assert_eq!([&info.person, &info.machines[0].person], [&name; 2], "told by its new name before it restarts");
        team.put_member(&fred, bob.public(), "bob", "xps2", true);
        d.merge_state(&team);
        assert_eq!(restarts(), 1, "more news on the way out starts no second one");
    }

    #[tokio::test]
    async fn a_machine_that_never_signed_in_restarts_once_it_lets_in_one_that_did() {
        let cfg = Config { person: Some("sam".into()), ..Default::default() };
        let d = Arc::new(super::super::test_daemon(cfg));
        let (fred, lap) = (iroh::SecretKey::generate(), iroh::SecretKey::generate());
        let mut team = TeamState::found("acme", "fred", "box", &fred);
        team.put_member(&fred, d.key.public(), "sam", &d.machine, true);
        team.invite(&d.key, "for-sams-laptop", 1, Some("sam".into()));
        let id = team.id.clone();
        d.inner.lock().unwrap().team = Some(team);
        let restarts = || tokio::runtime::Handle::current().metrics().num_alive_tasks();
        let req = crate::net::JoinRequest {
            team: id,
            secret: "for-sams-laptop".into(),
            person: "sam".into(),
            machine: "laptop".into(),
            proof: Some(crate::proof::tests::proof("u_sam", "sam", &lap.public())),
            introduction: None,
            owner_only: true,
            waits: false,
        };
        // `invite --me` here, never signed in, and sam's laptop, signed in, joins with it: this machine is sam's only
        // on its own word now, so it goes by its key.
        let (state, _) = d.redeem(lap.public(), &req).unwrap();
        assert_eq!(state.member(&lap.public()).unwrap().person, "sam");
        assert_ne!(state.member(&d.key.public()).unwrap().person, d.person);
        assert_eq!(restarts(), 0, "not before the joiner has its answer");
        d.restart_if_renamed();
        assert_eq!(restarts(), 1);
    }

    /// alex's signed-in machine `d` in fred's team, with `bob` in it too.
    fn alex_signed_in() -> (Arc<Daemon>, iroh::SecretKey, String) {
        let cfg = Config { person: Some("alex".into()), ..Default::default() };
        let d = Arc::new(super::super::test_daemon(cfg));
        let fred = iroh::SecretKey::generate();
        let mut team = TeamState::found("acme", "fred", "box", &fred);
        team.put_member(&fred, d.key.public(), "alex", &d.machine, true);
        team.attest(&d.key.public(), &crate::proof::tests::proof("u_alex", "alex", &d.key.public()));
        let id = team.id.clone();
        d.inner.lock().unwrap().team = Some(team);
        (d, fred, id)
    }

    #[test]
    fn nothing_the_team_holds_comes_from_a_codes_words() {
        let (d, ..) = alex_signed_in();
        let (state, ticket, code) = d.new_invite(1, true).unwrap();
        let code = code.unwrap();
        assert!(state.invite_unused(&ticket.secret) && ticket.secret == code.secret);
        let shared = serde_json::to_string(&state).unwrap();
        assert!(!shared.contains(&code.words) && !shared.contains(&code.secret));
    }

    #[test]
    fn a_code_takes_three_wrong_tries_and_a_right_one_costs_none() {
        let (d, ..) = alex_signed_in();
        let code = d.new_invite(1, false).unwrap().2.unwrap();
        let at = invite::meeting(&code.words).public();
        for _ in 0..5 {
            assert_eq!(d.take_try(&at).unwrap().unwrap().words, code.words);
            d.give_try_back(&at).unwrap();
        }
        // Many at once get no more than three between them.
        let got = std::thread::scope(|s| {
            let all: Vec<_> = (0..20).map(|_| s.spawn(|| d.take_try(&at).unwrap().unwrap().tries_left)).collect();
            all.into_iter().map(|t| t.join().unwrap()).filter(|ok| *ok).count()
        });
        assert_eq!(got, 3);
        assert!(d.team_state().unwrap().invite_unused(&code.secret), "its long form still works");
        d.forget_code(&at);
        assert!(d.take_try(&at).unwrap().is_none());
    }

    #[test]
    fn an_upgrade_ends_the_searchable_codes_made_here_once() {
        let (d, fred, _) = alex_signed_in();
        let edit = |f: &dyn Fn(&mut TeamState)| f(d.inner.lock().unwrap().team.as_mut().unwrap());
        edit(&|t| {
            t.new_link(&d.key);
            t.invite(&d.key, "mine", 1, None);
            t.invite(&fred, "freds", 1, None);
        });
        let before = d.team_state().unwrap();
        d.inner.lock().unwrap().store.set("code:acid-acorn-acre-acid", "9999999999999").unwrap();
        d.end_searchable_codes().unwrap();
        let t = d.team_state().unwrap();
        assert!(!t.invite_unused("mine"));
        assert!(
            t.invite_unused("freds") && t.invite_unused(t.link_secret().unwrap()),
            "only this machine's one-time ones"
        );
        assert!(d.inner.lock().unwrap().store.prefixed("code:").unwrap().is_empty());
        // A teammate takes it over. It is kept for as long as a copy of it from before could be open (an entry past its
        // expiry is dropped after a week), so one who was away for long doesn't bring it back.
        let mut theirs = before.clone();
        assert!(theirs.merge(&t).unwrap() && !theirs.invite_unused("mine"));
        assert!(before.invites.iter().all(|(h, i)| t.invites[h].body.expires == i.body.expires));
        assert!(!t.clone().merge(&before).unwrap(), "the copy from before changes nothing");
        // Once: codes made since stay.
        let code = d.new_invite(1, false).unwrap().2.unwrap();
        d.end_searchable_codes().unwrap();
        assert!(d.team_state().unwrap().invite_unused(&code.secret));
    }

    #[test]
    fn a_demoted_machine_that_signs_in_goes_by_its_name_again() {
        let cfg = Config { person: Some("alex".into()), ..Default::default() };
        let d = Arc::new(super::super::test_daemon(cfg));
        let (fred, desk) = (iroh::SecretKey::generate(), iroh::SecretKey::generate());
        let mut team = TeamState::found("acme", "fred", "box", &fred);
        // `d` never signed in; another computer signed in as alex, not let in by `d`, takes the name.
        team.put_member(&fred, d.key.public(), "alex", &d.machine, true);
        team.put_member(&fred, desk.public(), "alex", "desk", true);
        team.attest(&desk.public(), &crate::proof::tests::proof("u_alex", "alex", &desk.public()));
        d.inner.lock().unwrap().team = Some(team);
        let me = d.key.public();
        assert_ne!(d.team_state().unwrap().member(&me).unwrap().person, "alex", "demoted");
        d.attach_proof(&crate::proof::tests::proof("u_alex", "alex", &me), None).unwrap();
        assert_eq!(d.team_state().unwrap().member(&me).unwrap().person, "alex");
        // A proof for a name it has no entry for is refused.
        assert!(d.attach_proof(&crate::proof::tests::proof("u_bob", "bob", &me), None).is_err());
    }

    #[test]
    fn a_retry_gets_the_state_and_signs_nothing_again() {
        let cfg = Config { person: Some("alex".into()), ..Default::default() };
        let d = Arc::new(super::super::test_daemon(cfg));
        let (fred, c) = (iroh::SecretKey::generate(), iroh::SecretKey::generate());
        let mut team = TeamState::found("acme", "fred", "box", &fred);
        team.put_member(&fred, d.key.public(), "alex", &d.machine, true);
        team.attest(&d.key.public(), &crate::proof::tests::proof("u_alex", "alex", &d.key.public()));
        team.invite(&fred, "for-carl", 1, None);
        let id = team.id.clone();
        d.inner.lock().unwrap().team = Some(team);
        let req = |person: &str| crate::net::JoinRequest {
            team: id.clone(),
            secret: "for-carl".into(),
            person: person.into(),
            machine: "pi".into(),
            proof: None,
            introduction: None,
            owner_only: false,
            waits: false,
        };
        d.redeem(c.public(), &req("carl")).unwrap();
        let signed = |d: &Daemon| d.team_state().unwrap().members[&c.public().to_string()].clone();
        let before = signed(&d);
        // Its first answer was lost: asked again, alex's machine answers with the state.
        let (again, new) = d.redeem(c.public(), &req("carl")).unwrap();
        assert!(!new);
        assert_eq!(again.member(&c.public()).unwrap().person, "carl");
        // A retry asking for alex's name gets nothing signed under it either.
        d.redeem(c.public(), &req("alex")).unwrap();
        let after = signed(&d);
        assert_eq!((after.sig, after.body.person), (before.sig, before.body.person));
        let alexs: Vec<_> =
            d.team_state().unwrap().active().filter(|m| m.person == "alex").map(|m| m.endpoint).collect();
        assert_eq!(alexs, [d.key.public()]);
    }
}
