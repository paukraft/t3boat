//! A machine's OneCLI agent session: Claude there sends its requests to the OneCLI gateway, which
//! adds the vault's credential, so the machine holds the session's token and no key of the
//! user's. The launcher (`provision.sh`) reads the two settings from a private file, and the
//! watchdog has T3 start Claude through the launcher while the file is there.
//!
//! The run loop keeps a machine put on OneCLI in step while it runs: a session started and
//! attached, extended at each wake, replaced once it ran out, and taken off when the machine
//! comes off OneCLI. One that someone ended in OneCLI is not replaced until the user asks.

use super::{provision, MachineRuntime, Power};
use crate::boat::Boat;
use crate::onecli::{self, Extended, Session};
use crate::proxy::auth::random_token;
use crate::store::{OnecliSession, OnecliUse, OnecliWish};
use anyhow::{bail, Context, Result};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A session is extended at each wake, and daily on a machine that stays up.
const RENEW_EVERY_SECS: i64 = 24 * 3600;
/// A wake this soon after leaves it as it is.
const RENEW_FRESH_SECS: i64 = 10 * 60;
/// Between tries while OneCLI refuses or can't be reached.
const RETRY: Duration = Duration::from_secs(5 * 60);

/// What a machine remembers of keeping its session in step.
#[derive(Default)]
pub struct Follow {
    /// One change at a time.
    busy: tokio::sync::Mutex<()>,
    /// It woke since its session was last extended.
    woke: AtomicBool,
    /// `Connection::changes` as last acted on.
    seen: AtomicU64,
    tried: Mutex<Option<Instant>>,
    /// Why the last try failed, in plain words, until one works.
    failure: Mutex<Option<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Work {
    /// Start a session and give the machine its settings.
    Attach,
    Renew,
    /// Take the settings off the machine and forget its use of OneCLI.
    Detach,
}

/// How the machine stands with OneCLI, to show.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum OnecliState {
    /// A session is attached: Claude and Codex run through OneCLI.
    On,
    /// None is attached yet.
    Pending,
    /// Someone ended its session in OneCLI.
    Ended,
}

impl MachineRuntime {
    /// How it stands with OneCLI, and why its last try failed. None: it is not on OneCLI.
    pub fn onecli_state(&self) -> Option<(OnecliState, Option<String>)> {
        let record = self.record.read().unwrap();
        let on = record.onecli.as_ref()?;
        let state = match (on.wish, &on.session) {
            (OnecliWish::Off, _) => return None,
            (OnecliWish::Ended, _) => OnecliState::Ended,
            (OnecliWish::On, Some(_)) => OnecliState::On,
            (OnecliWish::On, None) => OnecliState::Pending,
        };
        Some((state, self.onecli.failure.lock().unwrap().clone()))
    }

    /// What its session needs now, if anything. Asks nobody.
    fn onecli_work(&self) -> Option<Work> {
        let record = self.record.read().unwrap();
        let on = record.onecli.as_ref()?;
        match (on.wish, self.shared.onecli.link(), &on.session) {
            (OnecliWish::Off, ..) | (_, None, _) => Some(Work::Detach),
            (OnecliWish::Ended, ..) => None,
            // Older scripts know nothing of its settings: the run loop brings the new ones first.
            (OnecliWish::On, Some(_), None) => (record.provision_revision == provision::revision()).then_some(Work::Attach),
            (OnecliWish::On, Some(link), Some(session)) if session.vault != link.vault => Some(Work::Attach),
            (OnecliWish::On, Some(_), Some(session)) => {
                let due = chrono::Utc::now().timestamp() - session.renewed_at >= RENEW_EVERY_SECS;
                (due || self.onecli.woke.load(Ordering::Relaxed)).then_some(Work::Renew)
            }
        }
    }

    /// Called by the run loop each time round while the machine runs: has its session looked at
    /// when something changed (it woke, OneCLI was connected or disconnected, it was put on or
    /// taken off) or a retry is due. Returns at once: the work runs beside the loop, as OneCLI's
    /// answer and the copy to the machine take a while.
    pub(super) fn follow_onecli(self: &Arc<Self>, came_up: bool) {
        let follow = &self.onecli;
        if came_up {
            let now = chrono::Utc::now().timestamp();
            let session = self.record.read().unwrap().onecli.as_ref().and_then(|on| on.session.clone());
            follow.woke.store(session.is_none_or(|s| now - s.renewed_at >= RENEW_FRESH_SECS), Ordering::Relaxed);
        }
        let changes = self.shared.onecli.changes();
        let changed = follow.seen.swap(changes, Ordering::Relaxed) != changes;
        if self.onecli_work().is_none() {
            return;
        }
        {
            let mut tried = follow.tried.lock().unwrap();
            if !(came_up || changed) && tried.is_some_and(|t| t.elapsed() < RETRY) {
                return;
            }
            *tried = Some(Instant::now());
        }
        let this = self.clone();
        tokio::spawn(async move {
            let _ = this.keep_onecli().await;
        });
    }

    /// Brings its session in step, as `onecli_work` finds it, on a machine that runs. A create
    /// waits for this, so T3 Code first meets the machine with Claude signed in.
    pub async fn keep_onecli(&self) -> Result<()> {
        let _busy = self.onecli.busy.lock().await;
        let Some(work) = self.onecli_work() else {
            return Ok(());
        };
        let result = match work {
            Work::Attach => self.attach_onecli().await,
            Work::Renew => self.renew_onecli().await,
            Work::Detach => self.detach_onecli().await,
        };
        let was_failing = {
            let mut failure = self.onecli.failure.lock().unwrap();
            let was_failing = failure.is_some();
            *failure = result.as_ref().err().map(onecli::plain);
            was_failing
        };
        if let Err(e) = &result {
            tracing::warn!("OneCLI on {}: {e:#}", self.id());
            // Told once, and only of what the user sees: Claude there is not signed in.
            if work == Work::Attach && !was_failing {
                self.shared.notify(
                    format!("{} isn't on OneCLI yet", self.record().name),
                    format!("{}\nt3boat tries again while the machine runs. Until then its agents use their own sign-in.", onecli::plain(e)),
                );
            }
        }
        if was_failing || result.is_err() {
            self.shared.changed();
        }
        result
    }

    /// Puts the machine on OneCLI, or starts a new session after its last was ended there.
    /// Wakes it: its settings are a file there.
    pub async fn use_onecli(&self) -> Result<()> {
        if self.shared.onecli.link().is_none() {
            bail!("OneCLI is not connected");
        }
        {
            let _busy = self.onecli.busy.lock().await;
            self.update_record(|m| {
                let session = m.onecli.take().and_then(|on| on.session);
                m.onecli = Some(OnecliUse { wish: OnecliWish::On, session });
            });
        }
        self.ensure_awake("its OneCLI session").await?;
        self.keep_onecli().await
    }

    /// Takes the machine off OneCLI: its session is ended at once, its settings removed when it
    /// next runs.
    pub async fn leave_onecli(&self) {
        let _busy = self.onecli.busy.lock().await;
        let Some(on) = self.record().onecli else {
            return;
        };
        // Given up before it leaves the record: see `Connection::unrecorded`.
        if let Some(session) = &on.session {
            self.shared.onecli.end_later(&session.id);
        }
        self.update_record(|m| m.onecli = Some(OnecliUse { wish: OnecliWish::Off, session: None }));
        *self.onecli.failure.lock().unwrap() = None;
        // Its run loop takes the settings off now, if it runs.
        self.shared.onecli.touch();
    }

    /// Starts a session and gives the machine its settings.
    async fn attach_onecli(&self) -> Result<()> {
        let link = self.shared.onecli.link().context("OneCLI is not connected")?;
        let cli = self.shared.onecli.cli()?;
        let record = self.record();
        let session = cli.start_session(&link.vault, &provision::sandbox_name(&record.name)).await?;
        // Among those to end until the record holds it: a quit from here on must not leave it
        // live with its token lost.
        self.shared.onecli.starting(&session.id);
        self.shared.persist();
        if let Err(e) = attach(&self.shared.boat, &self.sandbox_id(), &session).await {
            self.shared.onecli.end_later(&session.id);
            self.shared.persist();
            return Err(e.context("giving the machine its OneCLI session"));
        }
        let new = OnecliSession { id: session.id.clone(), vault: link.vault, renewed_at: chrono::Utc::now().timestamp() };
        let mut replaced = None;
        self.update_record(|m| {
            let on = m.onecli.get_or_insert_with(OnecliUse::default);
            replaced = on.session.replace(new);
        });
        self.shared.onecli.recorded(&session.id);
        if let Some(old) = replaced {
            self.shared.onecli.end_later(&old.id);
        }
        // Deleted meanwhile: its record is saved no more.
        if self.power() == Power::Missing {
            self.shared.onecli.end_later(&session.id);
        }
        self.shared.persist();
        self.onecli.woke.store(false, Ordering::Relaxed);
        self.reroute_claude().await;
        Ok(())
    }

    /// Moves its session's end out again, or finds it over.
    async fn renew_onecli(&self) -> Result<()> {
        let Some(session) = self.record().onecli.and_then(|on| on.session) else {
            return Ok(());
        };
        match self.shared.onecli.cli()?.extend_session(&session.id).await? {
            Extended::Extended => {
                let now = chrono::Utc::now().timestamp();
                self.update_record(|m| {
                    let held = m.onecli.as_mut().and_then(|on| on.session.as_mut());
                    if let Some(s) = held.filter(|s| s.id == session.id) {
                        s.renewed_at = now;
                    }
                });
                self.onecli.woke.store(false, Ordering::Relaxed);
                Ok(())
            }
            // Past its end, as after a long sleep: another takes its place.
            Extended::RanOut => self.attach_onecli().await,
            // Someone ended it in OneCLI to stop this machine's use of the vault: no other is
            // started until the user asks. Its settings come off, or Claude would wait on a
            // token the gateway refuses, retrying for minutes before it says so.
            Extended::Ended => {
                detach(&self.shared.boat, &self.sandbox_id()).await.context("taking the ended OneCLI session's settings off the machine")?;
                self.update_record(|m| {
                    if let Some(on) = m.onecli.as_mut().filter(|on| on.wish == OnecliWish::On) {
                        *on = OnecliUse { wish: OnecliWish::Ended, session: None };
                    }
                });
                self.onecli.woke.store(false, Ordering::Relaxed);
                self.reroute_claude().await;
                self.shared.notify(
                    format!("{}'s OneCLI session was ended", self.record().name),
                    "Someone ended it in OneCLI, so its agents no longer run through OneCLI. Start a new session from the machine's details, or sign them in there.",
                );
                Ok(())
            }
        }
    }

    /// Takes the settings off the machine and forgets its use of OneCLI.
    async fn detach_onecli(&self) -> Result<()> {
        detach(&self.shared.boat, &self.sandbox_id()).await.context("taking OneCLI's settings off the machine")?;
        // Given up before it leaves the record: see `Connection::unrecorded`.
        if let Some(session) = self.record().onecli.and_then(|on| on.session) {
            self.shared.onecli.end_later(&session.id);
        }
        self.update_record(|m| m.onecli = None);
        self.reroute_claude().await;
        Ok(())
    }

    /// Has the watchdog point T3's Claude at the launcher, or away from it, now and not at its
    /// next check, and T3 look at its agents again: T3 Code's sign-in nudge follows. Best
    /// effort: an older watchdog has no such route, and gets there by itself within a minute.
    async fn reroute_claude(&self) {
        if let Err(e) = self.watchdog_post("/route-claude", serde_json::json!({})).await {
            tracing::debug!("rerouting Claude on {}: {e:#}", self.id());
        }
        if let Err(e) = self.refresh_agents().await {
            tracing::debug!("refreshing {}'s agents: {e:#}", self.id());
        }
    }
}

/// Gives the machine the session's settings. They travel in a file: the token must not
/// appear in any command line, which Boat keeps in the sandbox's history.
async fn attach(boat: &Boat, sandbox_id: &str, session: &Session) -> Result<()> {
    let script = attach_script(session)?;
    let name = format!("t3boat-onecli-{}.sh", random_token());
    let local = std::env::temp_dir().join(&name);
    crate::store::write_private(&local, script.as_bytes())?;
    let remote = format!("/tmp/{name}");
    let uploaded = boat.upload(sandbox_id, &local, &remote).await;
    let _ = std::fs::remove_file(&local);
    uploaded?;
    boat.exec_ok(sandbox_id, &format!("bash {remote}"), 60).await.map(drop)
}

/// Takes the settings away again: each agent goes back to Boat's credential, or its own login.
async fn detach(boat: &Boat, sandbox_id: &str) -> Result<()> {
    boat.exec_ok(sandbox_id, "rm -f \"$HOME/.t3boat/onecli.env\"", 60).await.map(drop)
}

/// Written beside and renamed into place, so an agent start never reads half a file. Removes
/// itself: it holds the token. Claude's two settings, and Codex's: the same token, sent to the
/// gateway's OpenAI route.
fn attach_script(session: &Session) -> Result<String> {
    let base_url = onecli::anthropic_base_url(&session.gateway)?;
    let openai_url = onecli::openai_base_url(&session.gateway)?;
    let token = token_word(&session.token)?;
    Ok(format!(
        "set -e; trap 'rm -f \"$0\"' EXIT; umask 077; d=\"$HOME/.t3boat\"; mkdir -p \"$d\"\n\
         printf '%s\\n' 'ANTHROPIC_BASE_URL={base_url}' 'ANTHROPIC_AUTH_TOKEN={token}' 'ONECLI_OPENAI_BASE_URL={openai_url}' > \"$d/onecli.env.next\"\n\
         mv -f \"$d/onecli.env.next\" \"$d/onecli.env\"\n"
    ))
}

/// An agent session's token, and nothing a shell reads as more than a word.
fn token_word(token: &str) -> Result<&str> {
    let rest = token.strip_prefix("oc_agent_").unwrap_or_default();
    if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')) {
        bail!("OneCLI handed out no agent session token");
    }
    Ok(token)
}

#[cfg(all(test, unix))]
mod tests {
    use super::{attach_script, token_word, OnecliState, RENEW_EVERY_SECS};
    use crate::boat::Boat;
    use crate::machine::{provision, Event, MachineRuntime, Shared};
    use crate::onecli::tests::{calls, fake};
    use crate::onecli::{Connection, Session};
    use crate::store::{Machine, OnecliLink, OnecliSession, OnecliUse, OnecliWish, Settings};
    use crate::t3desktop::T3Desktop;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex, RwLock};
    use tokio::sync::{mpsc, Notify};

    fn session(token: &str, gateway: &str) -> Session {
        Session { id: "s1".into(), token: token.into(), gateway: gateway.into() }
    }

    #[test]
    fn the_file_names_the_gateways_route_and_the_sessions_token() {
        let script = attach_script(&session("oc_agent_Ab1_-x", "https://gateway.onecli.sh:443")).unwrap();
        assert!(script.contains("'ANTHROPIC_BASE_URL=https://gateway.onecli.sh/r/api.anthropic.com'"), "{script}");
        assert!(script.contains("'ANTHROPIC_AUTH_TOKEN=oc_agent_Ab1_-x'"), "{script}");
        assert!(script.contains("'ONECLI_OPENAI_BASE_URL=https://gateway.onecli.sh/r/api.openai.com/v1'"), "{script}");
        // Private from its first byte, and the script that holds the token removes itself.
        assert!(script.contains("umask 077") && script.contains("trap 'rm -f \"$0\"' EXIT"), "{script}");
    }

    #[test]
    fn only_an_agent_sessions_token_and_a_plain_gateway_reach_the_script() {
        for bad in ["", "oc_agent_", "oc_key_abc", "oc_agent_a'b", "oc_agent_a b", "oc_agent_a$(id)", "sk-ant-oat01-abc"] {
            assert!(token_word(bad).is_err(), "{bad}");
            assert!(attach_script(&session(bad, "https://gateway.onecli.sh")).is_err(), "{bad}");
        }
        for bad in ["https://gw.acme.com/'; id; '", "gw.acme.com", "https://gw acme"] {
            assert!(attach_script(&session("oc_agent_abc", bad)).is_err(), "{bad}");
        }
    }

    /// A Boat CLI for one running machine: keeps what is copied to it and logs what runs there.
    /// `scp-fails` beside it: the copy fails, as on a machine going to sleep.
    const BOAT: &str = r#"#!/bin/sh
d=$(dirname "$0"); shift
case "$1" in
  scp) [ -f "$d/scp-fails" ] && { echo "sandbox is stopping" >&2; exit 1; }; cat "$2" > "$d/copied" ;;
  exec) echo "$8" >> "$d/ran"; printf '%s\n' '{"exitCode":0,"stdout":""}' ;;
  *) exit 1 ;;
esac
"#;

    struct Rig {
        machine: Arc<MachineRuntime>,
        dir: PathBuf,
        cli: PathBuf,
        events: mpsc::UnboundedReceiver<Event>,
        /// What reached the machine's watchdog.
        requests: Arc<Mutex<Vec<String>>>,
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
            let _ = std::fs::remove_dir_all(&self.cli);
        }
    }

    impl Rig {
        fn onecli_calls(&self) -> Vec<String> {
            calls(&self.cli).iter().map(|c| c.trim_end_matches(" --json update=off skill=off").to_owned()).collect()
        }
        fn read(&self, file: &str) -> String {
            std::fs::read_to_string(self.dir.join(file)).unwrap_or_default()
        }
        fn session(&self) -> Option<String> {
            self.machine.record().onecli.and_then(|on| on.session).map(|s| s.id)
        }
        fn notes(&mut self) -> Vec<String> {
            let mut titles = Vec::new();
            while let Ok(ev) = self.events.try_recv() {
                if let Event::Notify { title, .. } = ev {
                    titles.push(title);
                }
            }
            titles
        }
        fn shared(&self) -> &Shared {
            &self.machine.shared
        }
    }

    fn write_script(path: &Path, script: &str) {
        std::fs::write(path, script).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A running machine put on OneCLI as `on`, with OneCLI connected to vault `v1` unless
    /// `connected` is false.
    async fn rig(test: &str, on: Option<OnecliUse>, connected: bool) -> Rig {
        // Not the fake CLI's folder, which `fake` names `t3boat-onecli-…` and clears.
        let dir = std::env::temp_dir().join(format!("t3boat-machine-on-onecli-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("machine")).unwrap();
        write_script(&dir.join("boat"), BOAT);
        let (cli, cli_dir) = fake(&format!("machine-{test}"), None);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let watchdog = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let seen = seen.clone();
            async move {
                seen.lock().unwrap().push(format!("{} {}", req.method(), req.uri()));
                axum::Json(serde_json::json!({
                    "phase": "active", "busy": false, "workingThreads": 0, "workingSubagents": 0,
                    "cpuBusy": false, "agentsUnknown": false, "keepAwakeSecs": 0,
                    "keepAwakeForever": false, "idleSecs": 0, "sleepAfterSecs": 180,
                }))
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, watchdog).await });
        let link = connected.then(|| OnecliLink { vault: "v1".into(), vault_name: "Engineering".into() });
        let (tx, events) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            boat: Boat::at(dir.join("boat")),
            t3: T3Desktop::at(dir.join("t3")),
            settings: RwLock::new(Settings::default()),
            events: tx,
            http: reqwest::Client::new(),
            saving: Mutex::default(),
            costs_stale: Notify::new(),
            onecli: Connection::with_cli(link, cli),
        });
        let record = Machine {
            id: "bx_a".into(),
            sandbox_id: "bx_a".into(),
            name: "dev".into(),
            size: "small".into(),
            // Nothing listens there: T3's agents are not asked in these tests.
            upstream_url: "http://127.0.0.1:1".into(),
            upstream_token: "up".into(),
            watchdog_url: url,
            watchdog_secret: "secret".into(),
            local_port: 0,
            t3_version: "1.0.0".into(),
            provision_revision: provision::revision(),
            environment_id: "env".into(),
            client_tokens: Vec::new(),
            link_tokens: Vec::new(),
            created_at: 0,
            next_due_at: None,
            connect: false,
            saved_stop: None,
            onecli: on,
        };
        let machine = Arc::new(MachineRuntime::new(shared, record, dir.join("machine")));
        Rig { machine, dir, cli: cli_dir, events, requests }
    }

    fn on(session: Option<&str>, renewed_secs_ago: i64) -> Option<OnecliUse> {
        let session = session.map(|id| OnecliSession {
            id: id.into(),
            vault: "v1".into(),
            renewed_at: chrono::Utc::now().timestamp() - renewed_secs_ago,
        });
        Some(OnecliUse { wish: OnecliWish::On, session })
    }

    #[tokio::test]
    async fn a_machine_put_on_onecli_gets_a_session_and_its_settings() {
        let mut rig = rig("attach", on(None, 0), true).await;
        assert_eq!(rig.machine.onecli_state(), Some((OnecliState::Pending, None)));
        rig.machine.keep_onecli().await.unwrap();
        assert_eq!(rig.onecli_calls(), ["sessions create --vault v1 --services all --provider boat --kind claude --name t3boat · dev --for 30d"]);
        // The token went over in a file, and into no command line.
        assert!(rig.read("copied").contains("'ANTHROPIC_AUTH_TOKEN=oc_agent_secret'"));
        assert!(!rig.read("ran").contains("oc_agent_secret"));
        assert!(rig.read("ran").starts_with("bash /tmp/t3boat-onecli-"));
        // The record keeps the session's id, never its token, and nothing is left to end.
        assert_eq!(rig.session().as_deref(), Some("s1"));
        assert!(!serde_json::to_string(&rig.machine.record()).unwrap().contains("oc_agent_secret"));
        assert!(rig.shared().onecli.ending().is_empty() && rig.shared().onecli.unrecorded().is_empty());
        assert_eq!(rig.machine.onecli_state(), Some((OnecliState::On, None)));
        // The watchdog was told to route Claude now.
        assert_eq!(*rig.requests.lock().unwrap(), ["POST /route-claude"]);
        assert!(rig.notes().is_empty());
        // In step: nothing more to do.
        rig.machine.keep_onecli().await.unwrap();
        assert_eq!(rig.onecli_calls().len(), 1);
    }

    #[tokio::test]
    async fn a_session_that_never_reached_the_machine_is_ended_and_the_user_told_once() {
        let mut rig = rig("attach-fails", on(None, 0), true).await;
        std::fs::write(rig.dir.join("scp-fails"), "").unwrap();
        let err = rig.machine.keep_onecli().await.unwrap_err();
        assert!(format!("{err:#}").contains("giving the machine its OneCLI session"), "{err:#}");
        // Its token is lost with the copy: ended, not left live for 30 days.
        assert_eq!(rig.session(), None);
        assert_eq!(rig.shared().onecli.ending(), ["s1"]);
        assert!(rig.machine.onecli_state().unwrap().1.is_some());
        assert_eq!(rig.notes(), ["dev isn't on OneCLI yet"]);
        // Failing again says nothing more; working again clears it.
        rig.machine.keep_onecli().await.unwrap_err();
        assert!(rig.notes().is_empty());
        std::fs::remove_file(rig.dir.join("scp-fails")).unwrap();
        rig.machine.keep_onecli().await.unwrap();
        assert_eq!(rig.machine.onecli_state(), Some((OnecliState::On, None)));
    }

    #[tokio::test]
    async fn a_signed_out_onecli_leaves_the_machine_as_it_is_and_says_so_in_plain_words() {
        let mut rig = rig("signed-out", on(None, 0), true).await;
        std::fs::write(rig.cli.join("signed-out"), "").unwrap();
        rig.machine.keep_onecli().await.unwrap_err();
        // Nothing reached the machine, and no session was started to give up.
        assert_eq!(rig.read("copied"), "");
        assert!(rig.shared().onecli.ending().is_empty());
        assert_eq!(rig.machine.onecli_state(), Some((OnecliState::Pending, Some("You're signed out of OneCLI.".into()))));
        assert_eq!(rig.notes(), ["dev isn't on OneCLI yet"]);
        // Signed in again: the next try attaches it.
        std::fs::remove_file(rig.cli.join("signed-out")).unwrap();
        rig.machine.keep_onecli().await.unwrap();
        assert_eq!(rig.machine.onecli_state(), Some((OnecliState::On, None)));
    }

    #[tokio::test]
    async fn a_wake_extends_the_session_and_one_that_ran_out_is_replaced() {
        let rig = rig("renew", on(Some("s1"), 3600), true).await;
        // Nothing is due on a machine that stays up, within a day of the last renewal.
        rig.machine.keep_onecli().await.unwrap();
        assert!(rig.onecli_calls().is_empty());
        rig.machine.follow_onecli(true);
        rig.machine.keep_onecli().await.unwrap();
        assert_eq!(rig.onecli_calls(), ["sessions extend s1 --for 30d"]);
        let renewed = rig.machine.record().onecli.unwrap().session.unwrap().renewed_at;
        assert!(chrono::Utc::now().timestamp() - renewed < 60);
        assert_eq!(rig.read("copied"), "");

        // Past its end after a long sleep: another takes its place, and the old one is given up.
        let rig = self::rig("renew-ran-out", on(Some("ran-out"), RENEW_EVERY_SECS), true).await;
        rig.machine.keep_onecli().await.unwrap();
        assert_eq!(rig.session().as_deref(), Some("s1"));
        assert!(rig.read("copied").contains("oc_agent_secret"));
        assert_eq!(rig.shared().onecli.ending(), ["ran-out"]);
    }

    #[tokio::test]
    async fn a_session_someone_ended_is_not_replaced_until_the_user_asks() {
        let mut rig = rig("ended", on(Some("over"), RENEW_EVERY_SECS), true).await;
        rig.machine.keep_onecli().await.unwrap();
        // Its settings came off, so Claude doesn't wait on a refused token; no new session.
        assert_eq!(rig.read("ran").trim(), "rm -f \"$HOME/.t3boat/onecli.env\"");
        assert_eq!(rig.onecli_calls(), ["sessions extend over --for 30d", "sessions get over"]);
        assert_eq!(rig.machine.onecli_state(), Some((OnecliState::Ended, None)));
        assert_eq!(rig.notes(), ["dev's OneCLI session was ended"]);
        // Left alone from here on, wake after wake.
        rig.machine.follow_onecli(true);
        rig.machine.keep_onecli().await.unwrap();
        assert_eq!(rig.onecli_calls().len(), 2);
        // Asked: a new one is attached. (Awake already: the wake is the machine's own tests'.)
        rig.machine.update_record(|m| m.onecli = Some(OnecliUse::default()));
        rig.machine.keep_onecli().await.unwrap();
        assert_eq!(rig.machine.onecli_state(), Some((OnecliState::On, None)));
    }

    #[tokio::test]
    async fn a_machine_taken_off_onecli_has_its_session_ended_and_its_settings_removed() {
        let rig = rig("leave", on(Some("s1"), 60), true).await;
        rig.machine.leave_onecli().await;
        // Ended at once, asleep or not; no longer shown as on OneCLI.
        assert_eq!(rig.shared().onecli.ending(), ["s1"]);
        assert_eq!(rig.machine.onecli_state(), None);
        assert_eq!(rig.read("ran"), "");
        // Its settings come off when it runs.
        rig.machine.keep_onecli().await.unwrap();
        assert_eq!(rig.read("ran").trim(), "rm -f \"$HOME/.t3boat/onecli.env\"");
        assert_eq!(rig.machine.record().onecli, None);
        assert_eq!(*rig.requests.lock().unwrap(), ["POST /route-claude"]);

        // With OneCLI disconnected, a machine still marked as on it comes off the same way.
        let rig = self::rig("leave-disconnected", on(Some("s1"), 60), false).await;
        rig.machine.keep_onecli().await.unwrap();
        assert_eq!(rig.machine.record().onecli, None);
        assert_eq!(rig.shared().onecli.ending(), ["s1"]);
    }

    #[tokio::test]
    async fn a_machine_on_older_scripts_waits_for_the_new_ones() {
        let rig = rig("old-scripts", on(None, 0), true).await;
        rig.machine.update_record(|m| m.provision_revision = "older".into());
        rig.machine.keep_onecli().await.unwrap();
        assert!(rig.onecli_calls().is_empty());
        assert_eq!(rig.machine.onecli_state(), Some((OnecliState::Pending, None)));
    }
}
