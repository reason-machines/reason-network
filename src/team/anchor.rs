//! A local key explicitly chooses its custodian or delegates that choice to a trusted own computer.

use super::*;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnchorSelection {
    pub endpoint: Option<EndpointId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority: Option<EndpointId>,
    pub ts: i64,
}

impl TeamState {
    /// Membership and Reason proofs never grant routing authority. Every delegation starts with the local key's
    /// own signature; a fresh computer establishes it through an explicit own-machine invitation or local command.
    pub fn anchor_choice(&self, root: &EndpointId) -> Option<&Signed<AnchorSelection>> {
        // First, as most machines have chosen nothing: reading a member checks the whole team's proofs.
        self.anchors.get(&root.to_string())?;
        let person = &self.member(root)?.person;
        let mut signer = *root;
        let mut visited = HashSet::new();
        loop {
            if !visited.insert(signer)
                || !self.is_active(&signer)
                || self.member(&signer).is_none_or(|m| &m.person != person)
            {
                return None;
            }
            let choice = self.anchors.get(&signer.to_string())?;
            if let Some(authority) = choice.body.authority {
                signer = authority;
            } else {
                return Some(choice);
            }
        }
    }

    pub fn selected_anchor(&self, root: &EndpointId) -> Option<EndpointId> {
        let target = self.anchor_choice(root)?.body.endpoint?;
        (self.is_active(&target) && self.member(&target)?.person == self.member(root)?.person).then_some(target)
    }

    pub fn select_anchor(&mut self, key: &SecretKey, endpoint: Option<EndpointId>) -> Result<()> {
        self.write_anchor_choice(key, endpoint, None)
    }

    pub fn trust_anchor(&mut self, key: &SecretKey, authority: EndpointId) -> Result<()> {
        anyhow::ensure!(key.public() != authority, "a computer cannot delegate its anchor choice to itself");
        self.write_anchor_choice(key, None, Some(authority))
    }

    /// Follows the choice of the machine that let this one (`key`'s) in, if it did with an invite for its person's own
    /// machines (`invite --me`): the one this machine used last. Only for a join by that invite's words: nobody but the
    /// two of them has those.
    pub fn trust_inviter(&mut self, key: &SecretKey) -> Result<()> {
        let me = key.public();
        let used = self.invites.values().filter(|i| !i.body.reusable && i.body.used_by == Some(me));
        let Some(invite) = used.max_by_key(|i| i.body.ts) else { return Ok(()) };
        let inviter = invite.by;
        let mine = self.member(&me).is_some_and(|m| invite.body.person.as_deref() == Some(m.person.as_str()));
        // (Its entry now, not its admission: that one stays the first machine's that ever let it in.)
        if !mine || self.members.get(&me.to_string()).is_none_or(|m| m.by != inviter) {
            return Ok(());
        }
        self.trust_anchor(key, inviter)
    }

    /// Whose choice machine `id` follows, in words, if it signed that it follows another's: also while that one has
    /// chosen nothing, as it counts from the day it does.
    pub fn anchor_following(&self, id: &EndpointId) -> Option<String> {
        let authority = self.anchors.get(&id.to_string())?.body.authority?;
        let name = |id: &EndpointId| self.member(id).map_or_else(|| id.fmt_short().to_string(), |m| m.machine);
        let whose = name(&authority);
        Some(match self.selected_anchor(id) {
            Some(anchor) => format!("anchor: {} ({anchor}), following {whose}'s choice", name(&anchor)),
            None if !self.is_active(&authority) => {
                format!("anchor: none; it follows {whose}'s choice, and {whose} is no longer in the team")
            }
            None => format!("anchor: follows {whose}'s choice (none yet)"),
        })
    }

    fn write_anchor_choice(
        &mut self,
        key: &SecretKey,
        endpoint: Option<EndpointId>,
        authority: Option<EndpointId>,
    ) -> Result<()> {
        let me = key.public();
        let owner = self.member(&me).filter(|_| self.is_active(&me)).ok_or_else(|| anyhow!("not an active member"))?;
        if let Some(target) = endpoint.or(authority) {
            anyhow::ensure!(
                self.is_active(&target) && self.member(&target).is_some_and(|m| m.person == owner.person),
                "select one of your own active computers"
            );
        }
        let previous = self.anchors.get(&me.to_string()).map_or(0, |entry| entry.body.ts);
        let entry =
            Signed::new(AnchorSelection { endpoint, authority, ts: next_ts(previous) }, key, &self.id, "anchor");
        self.anchors.insert(me.to_string(), entry);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_signed_choices_or_delegations_authorize_a_custodian() {
        let (owner, vps, cloud, teammate, impostor) = (
            SecretKey::generate(),
            SecretKey::generate(),
            SecretKey::generate(),
            SecretKey::generate(),
            SecretKey::generate(),
        );
        let mut team = TeamState::found("test", "alex", "laptop", &owner);
        team.put_member(&owner, vps.public(), "alex", "vps", true);
        team.put_member(&vps, cloud.public(), "alex", "cloud", true);
        team.put_member(&owner, teammate.public(), "bob", "other", true);
        team.put_member(&teammate, impostor.public(), "alex", "fake", true);
        team.select_anchor(&owner, Some(vps.public())).unwrap();
        team.select_anchor(&impostor, Some(impostor.public())).unwrap();
        assert_eq!(team.selected_anchor(&owner.public()), Some(vps.public()));
        assert_eq!(team.selected_anchor(&cloud.public()), None, "a server-provided name or admission is insufficient");
        team.trust_anchor(&cloud, owner.public()).unwrap();
        assert_eq!(team.selected_anchor(&cloud.public()), Some(vps.public()));
        let mut fresh = TeamState::verified(&team).unwrap();
        assert_eq!(fresh.selected_anchor(&cloud.public()), Some(vps.public()));
        let mut old = team.clone();
        old.anchors.clear();
        fresh.merge(&old).unwrap();
        assert_eq!(fresh.selected_anchor(&owner.public()), Some(vps.public()));
        team.select_anchor(&owner, None).unwrap();
        assert_eq!(team.selected_anchor(&cloud.public()), None);
    }

    #[test]
    fn a_removed_or_reclassified_delegation_bridge_cannot_restore_an_old_choice() {
        let (owner, bridge, selector, vps) =
            (SecretKey::generate(), SecretKey::generate(), SecretKey::generate(), SecretKey::generate());
        let mut team = TeamState::found("test", "alex", "laptop", &owner);
        for (key, name) in [(&bridge, "bridge"), (&selector, "selector"), (&vps, "vps")] {
            team.put_member(&owner, key.public(), "alex", name, true);
        }
        team.select_anchor(&owner, Some(vps.public())).unwrap();
        team.select_anchor(&selector, Some(selector.public())).unwrap();
        team.trust_anchor(&bridge, selector.public()).unwrap();
        team.trust_anchor(&owner, bridge.public()).unwrap();
        assert_eq!(team.selected_anchor(&owner.public()), Some(selector.public()));
        team.put_member(&selector, bridge.public(), "alex", "bridge", false);
        assert_eq!(team.selected_anchor(&owner.public()), None);
        team.put_member(&selector, bridge.public(), "bob", "bridge", true);
        assert_eq!(team.selected_anchor(&owner.public()), None);
        team.select_anchor(&owner, Some(vps.public())).unwrap();
        assert_eq!(team.selected_anchor(&owner.public()), Some(vps.public()));
    }

    #[test]
    fn cycles_and_forged_choices_fail_closed() {
        let (owner, vps) = (SecretKey::generate(), SecretKey::generate());
        let mut team = TeamState::found("test", "alex", "laptop", &owner);
        team.put_member(&owner, vps.public(), "alex", "vps", true);
        team.trust_anchor(&owner, vps.public()).unwrap();
        team.trust_anchor(&vps, owner.public()).unwrap();
        assert_eq!(team.selected_anchor(&owner.public()), None);
        let mut other = team.clone();
        other.select_anchor(&owner, Some(vps.public())).unwrap();
        other.anchors.get_mut(&owner.public().to_string()).unwrap().body.endpoint = Some(owner.public());
        team.merge(&other).unwrap();
        assert_eq!(team.selected_anchor(&owner.public()), None);
    }

    /// `joiner` joins `team` at the machine of `by`, with an invite of its for alex's own machines.
    fn let_in(team: &mut TeamState, by: &SecretKey, joiner: &SecretKey) {
        let secret = random_secret();
        team.invite(by, &secret, 1, Some("alex".into()));
        assert!(team.redeem(by, &secret, "alex", joiner.public(), None, false).unwrap());
        team.put_member(by, joiner.public(), "alex", "cloud", true);
    }

    /// The entry of an invite by `by` that `joiner` used: for `person`'s own machines, or for anyone.
    fn used(team: &mut TeamState, by: &SecretKey, joiner: &SecretKey, person: Option<&str>) {
        let secret = random_secret();
        team.invite(by, &secret, 1, person.map(str::to_string));
        let invite = team.invites[&hash(&secret)].body.clone();
        let ts = team.invites.values().map(|i| i.body.ts).max().unwrap() + 1;
        let used = Invite { used_by: Some(joiner.public()), ts, ..invite };
        team.invites.insert(hash(&secret), Signed::new(used, by, &team.id, "invite"));
    }

    #[test]
    fn a_join_by_an_own_machines_invite_follows_the_inviter_and_says_so_before_it_has_chosen() {
        let (owner, vps, cloud) = (SecretKey::generate(), SecretKey::generate(), SecretKey::generate());
        let mut team = TeamState::found("test", "alex", "studio", &owner);
        team.put_member(&owner, vps.public(), "alex", "vps", true);
        let_in(&mut team, &owner, &cloud);
        assert_eq!(team.anchor_following(&cloud.public()), None);
        team.trust_inviter(&cloud).unwrap();
        let says = |team: &TeamState| team.anchor_following(&cloud.public()).unwrap();
        assert_eq!(says(&team), "anchor: follows studio's choice (none yet)");
        team.select_anchor(&owner, Some(vps.public())).unwrap();
        assert_eq!(team.selected_anchor(&cloud.public()), Some(vps.public()));
        assert_eq!(says(&team), format!("anchor: vps ({}), following studio's choice", vps.public()));
        team.put_member(&vps, owner.public(), "alex", "studio", false);
        assert_eq!(team.selected_anchor(&cloud.public()), None);
        assert_eq!(says(&team), "anchor: none; it follows studio's choice, and studio is no longer in the team");
        assert_eq!(team.anchor_following(&vps.public()), None, "a choice of its own follows nobody");
    }

    #[test]
    fn a_computer_that_joins_again_through_another_of_its_persons_follows_that_one() {
        let (owner, vps, cloud) = (SecretKey::generate(), SecretKey::generate(), SecretKey::generate());
        let mut team = TeamState::found("test", "alex", "studio", &owner);
        team.put_member(&owner, vps.public(), "alex", "vps", true);
        let_in(&mut team, &owner, &cloud);
        team.trust_inviter(&cloud).unwrap();
        team.put_member(&owner, cloud.public(), "alex", "cloud", false);
        std::thread::sleep(std::time::Duration::from_millis(5));
        let_in(&mut team, &vps, &cloud);
        team.trust_inviter(&cloud).unwrap();
        assert_eq!(team.anchor_following(&cloud.public()).unwrap(), "anchor: follows vps's choice (none yet)");
    }

    #[test]
    fn no_other_join_follows_anyone() {
        let (owner, cloud) = (SecretKey::generate(), SecretKey::generate());
        let mut plain = TeamState::found("test", "alex", "studio", &owner);
        plain.put_member(&owner, cloud.public(), "alex", "cloud", true);
        plain.trust_inviter(&cloud).unwrap();
        assert!(plain.anchors.is_empty(), "no invite");
        // An earlier invite for its own machines, then one for anyone: the last one it used counts.
        let mut again = TeamState::found("test", "alex", "studio", &owner);
        let_in(&mut again, &owner, &cloud);
        used(&mut again, &owner, &cloud, None);
        again.trust_inviter(&cloud).unwrap();
        assert!(again.anchors.is_empty(), "the last invite was for anyone");
        // Another's machine can't sign that a computer used an invite of its and have it followed.
        let bob = SecretKey::generate();
        let mut forged = TeamState::found("test", "alex", "studio", &owner);
        forged.put_member(&owner, bob.public(), "bob", "xps", true);
        forged.put_member(&owner, cloud.public(), "alex", "cloud", true);
        used(&mut forged, &bob, &cloud, Some("alex"));
        forged.trust_inviter(&cloud).unwrap();
        assert!(forged.anchors.is_empty(), "not the one that let it in");
        // Nor by signing its entry too, as if it had let it in: only a machine of the same person is ever followed.
        let mine = forged.members[&cloud.public().to_string()].body.clone();
        let entry = Signed::new(Member { ts: mine.ts + 1, ..mine }, &bob, &forged.id, "member");
        forged.members.insert(cloud.public().to_string(), entry);
        assert!(forged.trust_inviter(&cloud).is_err());
        assert!(forged.anchors.is_empty(), "another person's machine");
    }
}
