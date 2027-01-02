//! Letting people in. A team link or a four-word code only lets its holder ask: someone in the team says yes in a pop-up
//! on the machine asked. A link is easily shared further than meant (an agent's context, a shell's history), and so
//! are a code's four words.

use super::{Daemon, ask, ask::Answer, log};
use iroh::EndpointId;
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{sync::watch, time::Instant};

/// How long the question stays up. The door holds one at a time, so a stranger with the link can't keep it for long.
const OPEN: Duration = Duration::from_secs(600);
/// How long a yes stands for a joiner who had stopped waiting, to ask again.
const YES_STANDS: Duration = Duration::from_secs(3600);
/// Nobody is asked about for this long after a no: whoever has the link could ask again at once, for good.
const QUIET: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });

/// A joiner's machine and the name it asks for: a yes is for both.
type Who = (EndpointId, String);

/// A joiner as the person is told of it: its name and computer (slugs), and the email of the Reason account it signed in
/// with. A name says little: anyone can have an account under it.
pub(super) struct Joiner {
    pub person: String,
    pub machine: String,
    /// None: not signed in. Empty: signed in, but Reason vouches for no email.
    pub email: Option<String>,
    /// It came with a four-word code, not the team's link.
    pub by_code: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Said {
    Yes,
    No,
    /// Nobody answered, or could be asked: why.
    Nothing(String),
}

#[derive(Default)]
pub(super) struct Door {
    /// Who the pop-up now up is about, and what comes of it.
    up: Option<(Who, watch::Receiver<Option<Said>>)>,
    yes: HashMap<Who, Instant>,
    quiet_until: Option<Instant>,
}

impl Daemon {
    /// Asks this machine's person whether `joiner` may join, and waits up to `patience` for the answer.
    pub(super) async fn at_the_door(self: &Arc<Self>, id: EndpointId, joiner: &Joiner, patience: Duration) -> Said {
        let who = (id, joiner.person.clone());
        let mut answer = {
            let mut door = self.door.lock().unwrap();
            door.yes.retain(|_, at| at.elapsed() < YES_STANDS);
            if door.yes.contains_key(&who) {
                return Said::Yes;
            }
            match &door.up {
                Some((up, answer)) if *up == who => answer.clone(),
                Some(_) => return self.not_now(),
                None if door.quiet_until.is_some_and(|t| Instant::now() < t) => return self.not_now(),
                None => {
                    let team = self.team_state().map(|t| t.shown_name()).unwrap_or_default();
                    let question = question(&team, joiner);
                    let Some(cmd) = self.pop_up_at_the_door(&question) else {
                        return self.no_screen();
                    };
                    let (tx, rx) = watch::channel(None);
                    door.up = Some((who.clone(), rx.clone()));
                    log(&format!("asking {} whether {} on {} may join", self.person, joiner.person, joiner.machine));
                    tokio::spawn(self.clone().ask_about(who, cmd, tx));
                    rx
                }
            }
        };
        let said = tokio::time::timeout(patience, answer.wait_for(Option::is_some)).await;
        match said {
            Ok(Ok(said)) => said.clone().expect("waited for it"),
            _ => self.unanswered(),
        }
    }

    #[cfg(not(test))]
    fn pop_up_at_the_door(&self, question: &str) -> Option<std::process::Command> {
        ask::dialog(&ask::Popup { title: "Join request", question, secs: OPEN.as_secs(), ..Default::default() })
    }

    /// A test's stand-in for the pop-up, or no screen.
    #[cfg(test)]
    fn pop_up_at_the_door(&self, question: &str) -> Option<std::process::Command> {
        let mut cmd = crate::util::no_window(std::process::Command::new(self.agent_bin("pop-up")?));
        cmd.arg(question);
        Some(cmd)
    }

    /// Shows the question until it is answered or closes. The answer stands whether or not the joiner still waits.
    async fn ask_about(self: Arc<Self>, who: Who, cmd: std::process::Command, tx: watch::Sender<Option<Said>>) {
        let shown = tokio::time::timeout(OPEN + Duration::from_secs(60), ask::show(cmd)).await;
        let said = match shown {
            Ok(Ok(out)) => match ask::parse(&out, false).0 {
                Answer::Approved(_) => Said::Yes,
                Answer::Denied(_) => Said::No,
                _ => self.unanswered(),
            },
            Ok(Err(e)) => {
                log(&format!("join pop-up failed: {e}"));
                self.no_screen()
            }
            Err(_) => self.unanswered(),
        };
        log(&format!("{} joining as {}: {said:?}", who.0.fmt_short(), who.1));
        let mut door = self.door.lock().unwrap();
        door.up = None;
        match said {
            Said::Yes => drop(door.yes.insert(who, Instant::now())),
            Said::No => door.quiet_until = Some(Instant::now() + QUIET),
            Said::Nothing(_) => {}
        }
        let _ = tx.send(Some(said));
    }

    /// A yes lets a machine in once: removed later, it is asked about again.
    pub(super) fn yes_used(&self, joiner: &EndpointId) {
        self.door.lock().unwrap().yes.retain(|(id, _), _| id != joiner);
    }

    fn unanswered(&self) -> Said {
        Said::Nothing(format!(
            "{} was asked to let you in and hasn't answered yet: run this again in a few minutes",
            self.person
        ))
    }

    fn not_now(&self) -> Said {
        Said::Nothing(format!("{} can't be asked to let you in right now: try again in a few minutes", self.person))
    }

    fn no_screen(&self) -> Said {
        Said::Nothing(format!(
            "someone in the team has to let you in, and {} has no screen to ask {} on: try again while a teammate is \
             at their computer, or ask for a one-time invite (`{} invite --code`) and join with its long form",
            self.machine,
            self.person,
            crate::CLI
        ))
    }
}

/// What the person is asked, with what they can tell the joiner by.
fn question(team: &str, j: &Joiner) -> String {
    let (person, machine) = (&j.person, &j.machine);
    // Whole, and in letters nothing else looks like, or not at all: the person decides by it.
    let whole = |e: &str| !e.is_empty() && e.len() <= 100 && e.bytes().all(|b| b.is_ascii_graphic());
    let proof = match j.email.as_deref() {
        Some(email) if whole(email) => format!("Signed in to Reason with {email}."),
        Some("") => "Signed in to Reason, which hasn't confirmed an email address for them.".to_string(),
        Some(_) => "Signed in to Reason, with an address that can't be shown here.".to_string(),
        None => "Not signed in to Reason: the name is only what they typed.".to_string(),
    };
    // A code is good for one computer, so there is nothing to replace.
    let no = if j.by_code {
        "Answer No.".to_string()
    } else {
        format!("Answer No, and run `{} link --new`: the old link stops working.", crate::CLI)
    };
    format!(
        "Let {person} into {team}, from the computer {machine}?\n\n{proof} Their agents can then message yours.\n\nNot \
         expecting them? {no}"
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{
        daemon::{Refused, test_daemon},
        net::JoinRequest,
        proof::tests::proof,
        team::TeamState,
    };
    use iroh::SecretKey;

    const NOW: Duration = Duration::from_secs(20);

    /// alex's signed-in machine in fred's team, with a team link.
    fn alexs() -> (Arc<Daemon>, SecretKey, JoinRequest) {
        let cfg = crate::config::Config { person: Some("alex".into()), ..Default::default() };
        let d = Arc::new(test_daemon(cfg));
        let fred = SecretKey::generate();
        let mut team = TeamState::found("acme", "fred", "box", &fred);
        team.put_member(&fred, d.key.public(), "alex", &d.machine, true);
        team.attest(&d.key.public(), &proof("u_alex", "alex", &d.key.public()));
        team.new_link(&fred);
        let req = JoinRequest {
            team: team.id.clone(),
            secret: team.link_secret().unwrap().into(),
            person: "carl".into(),
            machine: "pi".into(),
            proof: None,
            introduction: None,
            owner_only: false,
            waits: true,
        };
        d.inner.lock().unwrap().team = Some(team);
        (d, fred, req)
    }

    fn is_in(d: &Daemon, who: &SecretKey) -> bool {
        d.team_state().unwrap().is_active(&who.public())
    }

    #[tokio::test]
    async fn a_link_lets_in_only_who_the_person_says_yes_to() {
        let (d, _, req) = alexs();
        let carl = SecretKey::generate();
        // No screen: nobody can say yes, and the joiner hears what to do.
        let Err(Refused::Later(e)) = d.let_in(carl.public(), &req, false, NOW).await else { panic!() };
        assert!(e.to_string().contains("no screen") && e.to_string().contains("invite --code"), "{e}");
        assert!(!is_in(&d, &carl));
        // A no, and the next one isn't even asked about for a while.
        d.answers("echo deny");
        assert!(matches!(d.let_in(carl.public(), &req, false, NOW).await, Err(Refused::Never(_))));
        d.answers("echo approve");
        let again = SecretKey::generate();
        assert!(matches!(d.let_in(again.public(), &req, false, NOW).await, Err(Refused::Later(_))));
        assert!(!is_in(&d, &carl) && !is_in(&d, &again));
        tokio::time::sleep(QUIET).await;
        // A yes, to a question that says who, where from and that the name is only typed.
        let asked = d.answers(r#"echo "$1" >"$0.asked"; echo approve"#).with_extension("asked");
        assert!(d.let_in(carl.public(), &req, false, NOW).await.is_ok_and(|(_, new)| new));
        assert!(is_in(&d, &carl));
        let asked = std::fs::read_to_string(asked).unwrap();
        assert!(
            asked.contains("Let carl into acme, from the computer pi?") && asked.contains("only what they typed"),
            "{asked}"
        );
    }

    #[tokio::test]
    async fn a_yes_that_comes_late_is_for_that_machine_and_name_and_for_once() {
        let (d, fred, req) = alexs();
        let (carl, eve) = (SecretKey::generate(), SecretKey::generate());
        d.answers("sleep 1; echo approve");
        let Err(Refused::Later(e)) = d.let_in(carl.public(), &req, false, Duration::ZERO).await else { panic!() };
        assert!(e.to_string().contains("hasn't answered yet"), "{e}");
        // While it is up, someone else isn't asked about, and doesn't get the answer.
        assert!(matches!(d.let_in(eve.public(), &req, false, NOW).await, Err(Refused::Later(_))));
        tokio::time::timeout(NOW, async {
            while d.door.lock().unwrap().up.is_some() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        d.answers("echo nothing");
        let as_dave = JoinRequest { person: "dave".into(), ..req.clone() };
        assert!(d.let_in(carl.public(), &as_dave, false, NOW).await.is_err(), "the yes was for carl");
        assert!(d.let_in(eve.public(), &req, false, NOW).await.is_err(), "and for that machine");
        assert!(d.let_in(carl.public(), &req, false, NOW).await.is_ok());
        // Removed, it is asked about again.
        d.inner.lock().unwrap().team.as_mut().unwrap().put_member(&fred, carl.public(), "carl", "pi", false);
        assert!(d.let_in(carl.public(), &req, false, NOW).await.is_err());
    }

    #[test]
    fn the_question_shows_the_accounts_email_and_nothing_it_could_hide_in_one() {
        let email =
            |e: &str| Joiner { person: "carl".into(), machine: "pi".into(), email: Some(e.into()), by_code: false };
        assert!(question("acme", &email("carl@example.com")).contains("Signed in to Reason with carl@example.com."));
        let long = format!("carl@acme.com.{}.evil", "a".repeat(90));
        for odd in ["a\n\nApproved@b.c", "carl@\u{430}cme.com", "a\u{202E}@b.c", &long] {
            let q = question("acme", &email(odd));
            assert!(q.contains("with an address that can't be shown here.") && !q.contains(odd), "{q}");
        }
    }

    #[tokio::test]
    async fn the_person_asked_sees_the_email_reason_introduces_the_joiner_with_and_nobody_keeps_it() {
        use crate::proof::tests::{claims, header, sign_with, signer};
        let (d, _, req) = alexs();
        let (carl, eve) = (SecretKey::generate(), SecretKey::generate());
        let hello = |sub: &str, k: &SecretKey, ttl: i64| {
            let mut h = header();
            h["typ"] = "reason-network-introduction".into();
            let mut c = claims(sub, "any", &k.public());
            c.as_object_mut().unwrap().remove("name");
            (c["email"], c["exp"]) = ("carl@acme.com".into(), (crate::util::now_ms() / 1000 + ttl).into());
            sign_with(signer(), h, c)
        };
        // One from when proofs still had an email, which nobody had confirmed: never shown.
        let old = proof("u_carl", "carl-t", &carl.public());
        let from = |introduction: Option<String>| JoinRequest { proof: Some(old.clone()), introduction, ..req.clone() };
        let email = |r: &JoinRequest| d.must_ask(carl.public(), r, false).unwrap().unwrap().email;
        let good = hello("u_carl", &carl, 60);
        assert_eq!(email(&from(Some(good.clone()))).unwrap(), "carl@acme.com");
        // Another account's, another machine's, an old one, one Reason didn't sign, a proof in its place, none.
        for other in [
            Some(hello("u_eve", &carl, 60)),
            Some(hello("u_carl", &eve, 60)),
            Some(hello("u_carl", &carl, -1)),
            Some(format!("{good}x")),
            Some(old.clone()),
            None,
        ] {
            assert_eq!(email(&from(other)).unwrap(), "");
        }
        assert!(email(&JoinRequest { proof: None, ..from(Some(good.clone())) }).is_none());
        // Nor is it a proof, which the whole team would keep.
        assert!(crate::proof::verify_ignoring_expiry(&good, &carl.public()).is_err());

        let asked = d.answers(r#"echo "$1" >"$0.asked"; echo approve"#).with_extension("asked");
        let (team, _) = d.let_in(carl.public(), &from(Some(good.clone())), false, NOW).await.ok().unwrap();
        assert!(std::fs::read_to_string(asked).unwrap().contains("Signed in to Reason with carl@acme.com."));
        let team = serde_json::to_string(&team).unwrap();
        assert!(team.contains(&old) && !team.contains(&good), "{team}");
    }

    #[test]
    fn who_came_with_a_code_is_not_kept_out_by_a_new_link() {
        let j = |by_code| Joiner { person: "carl".into(), machine: "pi".into(), email: Some(String::new()), by_code };
        assert!(question("acme", &j(false)).contains("which hasn't confirmed an email address for them."));
        assert!(question("acme", &j(false)).ends_with("link --new`: the old link stops working."));
        assert!(question("acme", &j(true)).ends_with("Not expecting them? Answer No."));
    }

    #[tokio::test]
    async fn only_who_is_known_needs_no_yes() {
        let (d, fred, req) = alexs();
        let ask = |k: &SecretKey, r: &JoinRequest, by_code| d.must_ask(k.public(), r, by_code).unwrap().is_some();
        let signed = |sub: &str, name: &str, k: &SecretKey| JoinRequest {
            proof: Some(proof(sub, name, &k.public())),
            introduction: None,
            person: name.into(),
            ..req.clone()
        };
        let new = SecretKey::generate();
        assert!(ask(&new, &req, false));
        assert!(ask(&new, &signed("u_carl", "carl", &new), false), "signed in, but nobody here knows carl");
        assert!(!ask(&new, &signed("u_alex", "alex", &new), false), "another computer of alex's");
        // A colleague, in the network alex's own Reason CLI says is their workspace's.
        let at = |workspace: Option<&str>, name: &str, k: &SecretKey, age: i64, ttl: i64| {
            use crate::proof::tests::{claims, header, sign_with, signer};
            let (mut c, now) = (claims(&format!("u_{name}"), name, &k.public()), crate::util::now_ms() / 1000);
            (c["iat"], c["exp"]) = ((now - age).into(), (now + ttl).into());
            if let Some(workspace) = workspace {
                c["workspace"] = workspace.into();
            }
            sign_with(signer(), header(), c)
        };
        let from =
            |k: &SecretKey, workspace| JoinRequest { proof: Some(at(workspace, "carl", k, 5, 60)), ..req.clone() };
        d.attach_proof(&at(Some("org-1"), "alex", &d.key, 50, 60), None).unwrap();
        assert!(ask(&new, &from(&new, Some("org-1")), false), "both proofs say so, but this is a team of friends");
        d.attach_proof(&at(None, "alex", &d.key, 45, 60), Some(("org-1", "another"))).unwrap_err();
        assert!(ask(&new, &from(&new, Some("org-1")), false), "said of another team");
        d.attach_proof(&at(None, "alex", &d.key, 40, 60), Some(("org-1", &req.team))).unwrap();
        assert!(!ask(&new, &from(&new, Some("org-1")), false));
        assert!(ask(&new, &from(&new, Some("org-2")), false), "another workspace's member");
        assert!(ask(&new, &from(&new, None), false), "a member whose verified email isn't at the company");
        for (age, ttl) in [(2 * 3600, 60), (60, -10)] {
            let old = JoinRequest { proof: Some(at(Some("org-1"), "carl", &new, age, ttl)), ..req.clone() };
            assert!(ask(&new, &old, false), "a proof from {age} s ago, good for {ttl} s");
        }
        // The same machine in another team since.
        let id = std::mem::replace(&mut d.inner.lock().unwrap().team.as_mut().unwrap().id, "other".into());
        let there = JoinRequest { team: "other".into(), ..from(&new, Some("org-1")) };
        assert!(d.must_ask(new.public(), &there, false).map_or(true, |who| who.is_some()));
        d.inner.lock().unwrap().team.as_mut().unwrap().id = id;
        // Who was removed asks again, from that machine and from another.
        let laptop = SecretKey::generate();
        {
            let mut g = d.inner.lock().unwrap();
            let t = g.team.as_mut().unwrap();
            t.put_member(&fred, laptop.public(), "carl", "laptop", true);
            assert!(t.attest(&laptop.public(), &at(Some("org-1"), "carl", &laptop, 30, 60)));
            t.put_member(&fred, laptop.public(), "carl", "laptop", false);
        }
        assert!(ask(&laptop, &from(&laptop, Some("org-1")), false));
        assert!(ask(&new, &from(&new, Some("org-1")), false));
        // An invite that lets nobody in asks nobody.
        assert!(d.must_ask(new.public(), &JoinRequest { secret: "guess".into(), ..req.clone() }, false).is_err());

        let team = |f: &dyn Fn(&mut TeamState)| f(d.inner.lock().unwrap().team.as_mut().unwrap());
        let (left, gone, gone2) = (SecretKey::generate(), SecretKey::generate(), SecretKey::generate());
        // One that left asks again; so does one that was removed, also by the account of another that was.
        team(&|t| {
            t.put_member(&fred, left.public(), "carl", "pi", true);
            t.put_member(&left, left.public(), "carl", "pi", false);
            for k in [&gone, &gone2] {
                t.put_member(&fred, k.public(), "mal", "box", true);
                t.attest(&k.public(), &proof("u_mal", "mal", &k.public()));
                t.put_member(&fred, k.public(), "mal", "box", false);
            }
        });
        assert!(ask(&left, &req, false));
        assert!(ask(&gone, &signed("u_mal", "mal", &gone), false));

        // A one-time invite made here: its long form is a secret, its four words are read out and typed, also `--me`'s.
        for me in [false, true] {
            let person = if me { "alex" } else { "carl" };
            let secret = d.new_invite(1, me).unwrap().1.secret;
            let with = JoinRequest { secret, person: person.into(), ..req.clone() };
            assert!(!ask(&new, &with, false));
            assert!(ask(&new, &with, true));
        }
        // Someone else's.
        team(&|t| t.invite(&fred, "freds", 1, None));
        assert!(ask(&new, &JoinRequest { secret: "freds".into(), ..req.clone() }, false));
    }
}
