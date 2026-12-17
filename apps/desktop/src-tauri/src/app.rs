//! The app's model: machines, settings, setup checks. UI-agnostic; the tray and the dev CLI
//! both drive it.

use crate::boat::{Boat, Starts};
use crate::machine::{provision, signin, Event, MachineRuntime, Power, Shared, WatchdogPhase};
use crate::onecli::{self, Connection};
use crate::proxy;
use crate::store::{Doomed, OnecliLink, OnecliUse, Settings, Spend, State, Store};
use crate::t3desktop::T3Desktop;
use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinHandle;

const FIRST_PORT: u16 = 47731;
/// Machines ever created here: deleted ones keep their port.
const PORTS: u16 = 1000;
/// How often a delete Boat hasn't confirmed is tried again.
const REAP_RETRY: Duration = Duration::from_secs(60);
/// Pending this long since this launch first tried it: the user is told, and it is tried on.
const REAP_WARN: Duration = Duration::from_secs(15 * 60);
/// Every machine's power is read from one `boat list` this often, or sooner after a failed one.
const BOAT_POLL: Duration = Duration::from_secs(60);
const BOAT_POLL_RETRY: Duration = Duration::from_secs(10);
/// Costs are looked up this often, and whenever a machine starts or stops.
const COSTS_EVERY: Duration = Duration::from_secs(300);
/// Opening the panel looks them up again once older than this.
const COSTS_FRESH: Duration = Duration::from_secs(30);

/// Why the app cannot run yet, in the order the user has to fix it.
#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum Setup {
    /// The first check is still running.
    #[default]
    Starting,
    Ready,
    InstallBoat,
    SignInBoat,
    InstallT3,
}

pub async fn check_setup() -> (Setup, Option<Boat>, Option<T3Desktop>) {
    let Some(boat) = Boat::locate() else { return (Setup::InstallBoat, None, None) };
    if !boat.account().await.is_ok_and(|a| a.signed_in) {
        return (Setup::SignInBoat, Some(boat), None);
    }
    let Some(t3) = T3Desktop::locate() else { return (Setup::InstallT3, Some(boat), None) };
    (Setup::Ready, Some(boat), Some(t3))
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum MachineState {
    Working,
    Idle,
    Sleeping,
    Asleep,
    Waking,
    Creating,
    Missing,
    Unknown,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MachineView {
    pub id: String,
    pub name: String,
    pub size: String,
    pub state: MachineState,
    pub detail: String,
    /// Why the last wake failed, in plain words, until one succeeds or T3 answers anyway; not while it wakes again.
    pub wake_error: Option<String>,
    /// Set while `detail` counts down, so the UI can tick it between updates.
    pub countdown: Option<Countdown>,
    pub paired: bool,
    /// Its agents whose sign-in is known.
    pub agents: Vec<AgentLogin>,
    /// No agent there is signed in: it needs one of those t3boat can sign in.
    pub needs_sign_in: bool,
    /// The browser sign-in t3boat runs there.
    pub login: Option<crate::machine::login::LoginView>,
    /// Empty while unknown.
    pub t3_version: String,
    /// Its T3 projects as last seen, and those being added (with their progress).
    pub projects: Vec<crate::machine::projects::MachineProject>,
    /// When a "keep awake" runs out (unix ms); none when off or until stopped.
    pub keep_awake_until: Option<u64>,
    pub keep_awake_forever: bool,
    /// An agent there waits on the user: a resize waits for the next sleep.
    pub waiting: bool,
    /// T3 Connect is on: other devices reach it with the user's T3 account.
    pub connect: bool,
    /// How it stands with OneCLI; none while it is not on OneCLI.
    pub onecli: Option<OnecliStatus>,
}

/// A machine put on OneCLI: Claude there runs through a OneCLI agent session.
#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OnecliStatus {
    pub state: crate::machine::onecli::OnecliState,
    /// Why the last try to attach or extend its session failed, in plain words.
    pub error: Option<String>,
}

/// OneCLI as Settings shows it.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OnecliView {
    /// Its command line tool is on this computer.
    pub installed: bool,
    /// Who the tool is signed in as; none while it is signed out.
    pub account: Option<onecli::Account>,
    /// The vaults that sign-in reaches.
    pub vaults: Vec<onecli::Vault>,
    /// The vault machines get their agent sessions on; none while OneCLI is not connected.
    pub connected: Option<OnecliLink>,
    /// Why OneCLI couldn't be asked, in plain words.
    pub error: Option<String>,
}

/// `detail` as `template` with `{left}` filled in: the time left until `ends_at` (unix ms).
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Countdown {
    pub template: &'static str,
    pub ends_at: u64,
}

/// Deadlines under 2 s apart are the same: each status a machine reports puts its own at a
/// slightly different time.
impl PartialEq for Countdown {
    fn eq(&self, other: &Self) -> bool {
        self.template == other.template && self.ends_at.abs_diff(other.ends_at) < 2000
    }
}

impl Countdown {
    fn new(template: &'static str, secs: u64, from: SystemTime) -> Self {
        Self { template, ends_at: unix_ms_after(from, secs) }
    }

    fn text(&self, secs: u64) -> String {
        self.template.replace("{left}", &human_secs(secs))
    }
}

/// Saturates: `secs` comes from the machine and may be anything.
fn unix_ms_after(from: SystemTime, secs: u64) -> u64 {
    let from_ms = from.duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    from_ms.saturating_add(secs.saturating_mul(1000))
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineUsage {
    pub today: f64,
    pub month: f64,
    pub awake_secs_today: u64,
}

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Costs {
    pub today: f64,
    pub month: f64,
    pub starts_today: u64,
    /// None: Boat sets no limit.
    pub starts_limit: Option<u64>,
}

/// A machine being created: it holds its name and local port until it exists.
struct Creating {
    name: String,
    step: String,
    port: u16,
    /// Its Boat sandbox, once there is one.
    sandbox: Option<String>,
}

impl Creating {
    /// Its sandbox and the snapshot its watchdog saves, as `provision::create` names it: the
    /// machine's id is its first sandbox's.
    fn doomed(&self) -> Option<Doomed> {
        let id = self.sandbox.as_ref()?;
        Some(Doomed { sandbox: Some(id.clone()), snapshot: Some(provision::snapshot_name(&self.name, id)) })
    }
}

/// What the reaper knows this launch of one it deletes.
struct Reaping {
    since: Instant,
    /// The user was told it stays pending.
    told: bool,
    /// Its delete ran: only then does Boat's list leaving it out confirm it gone.
    deleted: bool,
}

struct Running {
    machine: Arc<MachineRuntime>,
    tasks: Vec<JoinHandle<()>>,
}

pub struct App {
    pub shared: Arc<Shared>,
    store: Store,
    data_dir: PathBuf,
    machines: RwLock<Vec<Running>>,
    creating: Mutex<Vec<Creating>>,
    starts: Mutex<Starts>,
    /// When costs were last looked up.
    costs_at: Mutex<Option<Instant>>,
    /// By sandbox id, gone sandboxes included: `Spend`.
    spend: Mutex<HashMap<String, Spend>>,
    retired_ports: Mutex<Vec<u16>>,
    /// What the reaper deletes until Boat confirms it gone. Saved, so a quit picks up next launch.
    doomed: Mutex<Vec<Doomed>>,
    /// Wakes the reaper for something just given up.
    reaper: Notify,
    /// Polls Boat now: a machine was added.
    power_poll: Notify,
    /// One OneCLI browser sign-in at a time.
    onecli_signing_in: tokio::sync::Mutex<()>,
    /// Its page and code, while it waits to be confirmed.
    onecli_sign_in: Mutex<Option<onecli::SignIn>>,
    /// The user gave it up.
    onecli_sign_in_cancel: Notify,
}

impl App {
    pub fn new(
        boat: Boat,
        t3: T3Desktop,
        data_dir: PathBuf,
        events: mpsc::UnboundedSender<Event>,
    ) -> Result<Arc<Self>> {
        let store = Store::new(&data_dir);
        let state = store.load().context("reading t3boat state")?;
        let sandboxes = state.pending_sandboxes.into_iter().map(|s| Doomed { sandbox: Some(s), snapshot: None });
        // A machine saved meanwhile owns its sandbox and snapshot.
        let doomed: Vec<Doomed> = state
            .doomed
            .into_iter()
            .chain(sandboxes)
            .filter(|d| !state.machines.iter().any(|m| d.sandbox.as_ref() == Some(&m.sandbox_id)))
            .collect();
        // A machine saved meanwhile owns its OneCLI session too.
        let held = |id: &String| state.machines.iter().filter_map(|m| m.onecli.as_ref()?.session.as_ref()).any(|s| s.id == *id);
        let ended_sessions = state.ended_sessions.iter().filter(|id| !held(id)).cloned().collect();
        let shared = Arc::new(Shared {
            boat,
            t3: t3.with_token_file(data_dir.join("t3-token")),
            settings: RwLock::new(state.settings.clone()),
            events,
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                // Boat answers an unrouted port with a redirect to its fallback page.
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            saving: Mutex::new(HashSet::new()),
            costs_stale: Notify::new(),
            onecli: Connection::new(state.onecli.clone(), ended_sessions),
        });
        let app = Arc::new(Self {
            shared,
            store,
            data_dir,
            machines: RwLock::new(Vec::new()),
            creating: Mutex::new(Vec::new()),
            starts: Mutex::new(Starts::default()),
            costs_at: Mutex::new(None),
            spend: Mutex::new(state.spend),
            retired_ports: Mutex::new(state.retired_ports),
            doomed: Mutex::new(doomed),
            reaper: Notify::new(),
            power_poll: Notify::new(),
            onecli_signing_in: tokio::sync::Mutex::new(()),
            onecli_sign_in: Mutex::new(None),
            onecli_sign_in_cancel: Notify::new(),
        });
        for record in state.machines {
            app.spawn(app.runtime(record));
        }
        tokio::spawn(app.clone().reap());
        tokio::spawn(app.clone().end_sessions());
        tokio::spawn(app.clone().follow_power());
        tokio::spawn(app.clone().follow_costs());
        Ok(app)
    }

    /// Follows every machine's power with one `boat list` a poll. One waking or going to sleep
    /// also asks for itself, more often (`MachineRuntime::run`).
    async fn follow_power(self: Arc<Self>) {
        loop {
            let wait = match self.poll_power().await {
                Ok(()) => BOAT_POLL,
                Err(e) => {
                    tracing::warn!("listing sandboxes: {e:#}");
                    BOAT_POLL_RETRY
                }
            };
            tokio::select! {
                _ = self.power_poll.notified() => {}
                _ = tokio::time::sleep(wait) => {}
            }
        }
    }

    async fn poll_power(&self) -> Result<()> {
        // Read before the list: a restore meanwhile moves a machine to a sandbox the list predates.
        // Missing is final: nothing left to ask about it.
        let machines: Vec<_> = self
            .machines()
            .into_iter()
            .filter(|m| m.power() != Power::Missing)
            .map(|m| (m.sandbox_id(), m))
            .collect();
        if machines.is_empty() {
            return Ok(());
        }
        let boat = &self.shared.boat;
        // Complete or cut short alike: a machine it leaves out is asked about on its own, after
        // every listed one, so a slow answer holds none of them up. Without a list, so is one
        // never seen yet: it would show Checking until a list works.
        let listing = boat.list().await;
        let mut omitted = Vec::new();
        for (id, m) in machines {
            match &listing {
                Ok(listing) => match listing.sandboxes.iter().find(|s| s.id == id) {
                    Some(sandbox) => {
                        m.observe(&id, Some(sandbox));
                    }
                    None => omitted.push((id, m)),
                },
                Err(_) if m.power() == Power::Unknown => omitted.push((id, m)),
                Err(_) => {}
            }
        }
        for (id, m) in omitted {
            match boat.find(&id).await {
                Ok(sandbox) => {
                    m.observe(&id, sandbox.as_ref());
                }
                Err(e) => tracing::warn!("boat info {id}: {e:#}"),
            }
        }
        listing.map(drop)
    }

    /// Looks costs up on a timer and whenever a machine starts or stops.
    async fn follow_costs(self: Arc<Self>) {
        loop {
            self.refresh_costs().await;
            tokio::select! {
                _ = self.shared.costs_stale.notified() => {}
                _ = tokio::time::sleep(COSTS_EVERY) => {}
            }
        }
    }

    /// Someone looks at the costs: looked up again unless just done.
    pub fn want_fresh_costs(&self) {
        if self.costs_at.lock().unwrap().is_none_or(|t| t.elapsed() >= COSTS_FRESH) {
            self.shared.costs_stale.notify_one();
        }
    }

    /// Deletes what was given up until Boat confirms each gone: a sandbox left behind bills
    /// without limit, and Boat can be down for a while. Done only on Boat's list or `info`, never
    /// on a delete's answer alone.
    async fn reap(self: Arc<Self>) {
        let mut reaping: HashMap<String, Reaping> = HashMap::new();
        loop {
            if self.reap_pass(&mut reaping).await {
                tokio::select! {
                    _ = self.reaper.notified() => {}
                    _ = tokio::time::sleep(REAP_RETRY) => {}
                }
            } else {
                self.reaper.notified().await;
            }
        }
    }

    /// Works each doomed pair, its sandbox first, its snapshot once the sandbox is confirmed
    /// gone. Returns whether any is left.
    async fn reap_pass(&self, reaping: &mut HashMap<String, Reaping>) -> bool {
        let doomed = self.doomed.lock().unwrap().clone();
        let boat = &self.shared.boat;
        let sandboxes = if doomed.iter().any(|d| d.sandbox.is_some()) {
            let listed = boat.list().await;
            listed.inspect_err(|e| tracing::warn!("listing sandboxes to confirm deletes: {e:#}")).ok()
        } else {
            None
        };
        let snapshots = if doomed.iter().any(|d| d.sandbox.is_none()) {
            let listed = boat.named_snapshots().await;
            listed.inspect_err(|e| tracing::warn!("listing snapshots to confirm deletes: {e:#}")).ok()
        } else {
            None
        };
        let mut confirmed = false;
        for pair in doomed {
            let mut left = pair.clone();
            if let Some(id) = &pair.sandbox {
                // Its snapshot is being saved: deleted after, or the save could outlive the
                // snapshot's delete.
                if self.shared.saving.lock().unwrap().contains(id) {
                    continue;
                }
                // Left out of a list cut short, or with no list, it is gone only if Boat says so
                // of it.
                let gone = async {
                    match &sandboxes {
                        Some(l) if l.sandboxes.iter().any(|s| s.id == *id) => false,
                        Some(l) if l.complete => true,
                        _ => matches!(boat.find(id).await, Ok(None)),
                    }
                };
                let delete = boat.delete(id);
                if !self.reap_one(reaping, id, gone, "sandbox", "boat delete", delete).await {
                    continue;
                }
                left.sandbox = None;
            }
            if let Some(name) = &pair.snapshot {
                let gone = async { snapshots.as_ref().is_some_and(|l| !l.contains(name)) };
                let delete = boat.delete_snapshot(name);
                if self.reap_one(reaping, name, gone, "saved snapshot", "boat snapshot rm", delete).await {
                    left.snapshot = None;
                }
            }
            if left != pair {
                confirmed = true;
                let mut doomed = self.doomed.lock().unwrap();
                if let Some(i) = doomed.iter().position(|d| *d == pair) {
                    if left == Doomed::default() {
                        doomed.remove(i);
                    } else {
                        doomed[i] = left;
                    }
                }
            }
        }
        if confirmed {
            self.shared.persist();
        }
        !self.doomed.lock().unwrap().is_empty()
    }

    /// Deletes `key` unless Boat confirms it `gone`, which counts only after a delete ran: a list
    /// can leave out one it still bills. Unconfirmed (as when Boat's answer failed), it is
    /// deleted again. Tells the user once of one pending past `REAP_WARN`. Returns whether it is
    /// confirmed gone.
    async fn reap_one(
        &self,
        reaping: &mut HashMap<String, Reaping>,
        key: &str,
        gone: impl Future<Output = bool>,
        what: &str,
        cmd: &str,
        delete: impl Future<Output = Result<()>>,
    ) -> bool {
        let p = reaping.entry(key.to_owned()).or_insert(Reaping { since: Instant::now(), told: false, deleted: false });
        if p.deleted && gone.await {
            reaping.remove(key);
            return true;
        }
        if let Err(e) = delete.await {
            tracing::warn!("deleting {what} {key}: {e:#}");
        }
        p.deleted = true;
        if !p.told && p.since.elapsed() >= REAP_WARN {
            p.told = true;
            self.shared.notify(
                "Boat hasn't confirmed a delete",
                format!("The {what} {key} may still be on Boat. t3boat keeps trying; `{cmd} {key}` deletes it by hand."),
            );
        }
        false
    }

    fn machine_dir(&self, id: &str) -> PathBuf {
        self.data_dir.join("machines").join(id)
    }

    fn runtime(&self, record: crate::store::Machine) -> Arc<MachineRuntime> {
        let dir = self.machine_dir(&record.id);
        Arc::new(MachineRuntime::new(self.shared.clone(), record, dir))
    }

    /// Starts the machine's proxy and background loop.
    fn spawn(&self, machine: Arc<MachineRuntime>) {
        let proxy_machine = machine.clone();
        let proxy = tokio::spawn(async move {
            let port = proxy_machine.record().local_port;
            if let Err(e) = proxy::serve(proxy_machine.clone()).await {
                tracing::error!("proxy on port {port} failed: {e:#}");
                proxy_machine.shared.notify(
                    "t3boat",
                    format!("{} cannot listen on port {port}: {e}", proxy_machine.record().name),
                );
            }
        });
        let runner = tokio::spawn(machine.clone().run());
        self.machines.write().unwrap().push(Running { machine, tasks: vec![proxy, runner] });
    }

    pub fn machines(&self) -> Vec<Arc<MachineRuntime>> {
        self.machines.read().unwrap().iter().map(|r| r.machine.clone()).collect()
    }

    /// By id, or by name ignoring case.
    pub fn machine(&self, machine: &str) -> Result<Arc<MachineRuntime>> {
        self.machines()
            .into_iter()
            .find(|m| m.id() == machine || m.record().name.eq_ignore_ascii_case(machine))
            .ok_or_else(|| anyhow!("no machine {machine}"))
    }

    pub fn settings(&self) -> Settings {
        self.shared.settings.read().unwrap().clone()
    }

    /// Only the event loop calls this on `Event::Persist`: one writer for the state file.
    pub fn save(&self) {
        // One lock at a time: a guard in a field initializer would live until the end of the `let`.
        let spend = self.spend.lock().unwrap().clone();
        let retired_ports = self.retired_ports.lock().unwrap().clone();
        // OneCLI sessions still starting, read before the machines they move to: see
        // `Connection::unrecorded`. Saved as ones to end, as a create's sandbox is.
        let starting = self.shared.onecli.unrecorded();
        // In this order: a sandbox moves from `creating` to a machine or `doomed`, and from a
        // machine to `doomed`, each added before it leaves, so a racing save sees it in one or
        // both, never neither. `App::new` gives "both" to the machine. A create still running is
        // saved as doomed: deleted at the next launch if the app quit before it finished.
        let creating: Vec<Doomed> = self.creating.lock().unwrap().iter().filter_map(Creating::doomed).collect();
        let machines = self.machines().iter().map(|m| m.record()).collect();
        let doomed = self.doomed.lock().unwrap().iter().cloned().chain(creating).collect();
        let mut ended_sessions = self.shared.onecli.ending();
        for id in starting {
            if !ended_sessions.contains(&id) {
                ended_sessions.push(id);
            }
        }
        let state = State {
            machines,
            settings: self.settings(),
            spend,
            retired_ports,
            doomed,
            onecli: self.shared.onecli.link(),
            ended_sessions,
            pending_sandboxes: Vec::new(),
        };
        if let Err(e) = self.store.save(&state) {
            tracing::error!("saving state: {e:#}");
        }
    }

    pub fn update_settings(&self, settings: Settings) {
        *self.shared.settings.write().unwrap() = settings;
        self.shared.persist();
    }

    /// Claims the name and a local port for a new machine, so concurrent creates never share
    /// either.
    fn reserve(&self, name: &str) -> Result<u16> {
        let mut creating = self.creating.lock().unwrap();
        let records: Vec<_> = self.machines().iter().map(|m| m.record()).collect();
        let names = records.iter().map(|m| &m.name).chain(creating.iter().map(|c| &c.name));
        if names.into_iter().any(|n| n.eq_ignore_ascii_case(name)) {
            bail!("a machine called {name} already exists");
        }
        let retired = self.retired_ports.lock().unwrap();
        let used: Vec<u16> = records
            .iter()
            .map(|m| m.local_port)
            .chain(creating.iter().map(|c| c.port))
            .chain(retired.iter().copied())
            .collect();
        let port = (FIRST_PORT..FIRST_PORT + PORTS)
            .find(|p| !used.contains(p) && std::net::TcpListener::bind(("127.0.0.1", *p)).is_ok())
            .ok_or_else(|| anyhow!("no free local port"))?;
        creating.push(Creating { name: name.to_owned(), step: "Preparing".into(), port, sandbox: None });
        Ok(port)
    }

    /// Saved before provisioning starts: a quit or crash from here on leaves the sandbox billed.
    fn set_creating_sandbox(&self, name: &str, sandbox: &str) {
        if let Some(c) = self.creating.lock().unwrap().iter_mut().find(|c| c.name == name) {
            c.sandbox = Some(sandbox.to_owned());
        }
        self.shared.persist();
    }

    fn set_creating_step(&self, name: &str, step: &str) {
        if let Some(c) = self.creating.lock().unwrap().iter_mut().find(|c| c.name == name) {
            c.step = step.to_owned();
        }
        self.shared.changed();
    }

    /// Creates a machine, then adds this computer's T3 projects `projects` (ids) to it. While
    /// OneCLI is connected the machine is put on it, unless `onecli` says no.
    pub async fn create_machine(
        self: &Arc<Self>,
        name: &str,
        size: &str,
        projects: Vec<String>,
        onecli: Option<bool>,
    ) -> Result<Arc<MachineRuntime>> {
        if !valid_name(name) {
            bail!("machine names are 1-32 lowercase letters, digits or dashes, starting with a letter or digit");
        }
        let port = self.reserve(name)?;
        self.shared.changed();
        let result = async {
            let version = self.shared.t3.version().await?;
            let mut record = provision::create(
                &self.shared.boat,
                name,
                size,
                &version,
                port,
                |sandbox| self.set_creating_sandbox(name, sandbox),
                |step| self.set_creating_step(name, step),
            )
            .await?;
            if onecli.unwrap_or(true) && self.shared.onecli.link().is_some() {
                record.onecli = Some(OnecliUse::default());
            }
            let machine = self.runtime(record);
            // Before pairing: T3 Code's onboarding needs the descriptor and session right away.
            // On failure the machine's loop primes it again.
            if let Err(e) = machine.prime().await {
                tracing::warn!("priming {}: {e:#}", machine.id());
            }
            if machine.record().onecli.is_some() {
                // Before pairing too: T3 Code first meets the machine with Claude signed in. A
                // failure is told and never the create's: the machine's loop tries again.
                self.set_creating_step(name, "Connecting Claude to OneCLI");
                let _ = machine.keep_onecli().await;
            }
            self.spawn(machine.clone());
            self.power_poll.notify_one();
            Ok::<_, anyhow::Error>(machine)
        }
        .await;
        // A failed create's sandbox goes to the reaper, with `creating` still locked: see `save`.
        let failed = {
            let mut creating = self.creating.lock().unwrap();
            let c = creating.iter().position(|c| c.name == name).map(|i| creating.remove(i));
            let doomed = c.filter(|_| result.is_err()).as_ref().and_then(Creating::doomed);
            let failed = doomed.is_some();
            if let Some(d) = doomed {
                self.doomed.lock().unwrap().push(d);
            }
            failed
        };
        self.shared.persist();
        self.shared.changed();
        // A start counts, whether or not the create got further.
        self.shared.costs_stale.notify_one();
        if failed {
            self.reaper.notify_one();
        }
        let machine = result?;
        let (app, m) = (self.clone(), machine.clone());
        tokio::spawn(async move {
            for id in projects {
                if let Err(e) = app.add_project(&m, &id).await {
                    tracing::warn!("adding project {id} to {}: {e:#}", m.id());
                    app.shared.notify(format!("A project didn't reach {}", m.record().name), crate::boat::plain(&e));
                }
            }
        });
        // The machine exists either way; its row still offers "Add to T3 Code".
        if let Err(e) = self.pair(&machine) {
            self.shared.notify(format!("Couldn't open T3 Code for {name}"), format!("{e:#}; use Add to T3 Code"));
        }
        Ok(machine)
    }

    /// This computer's T3 projects that can go to a machine: those with a git remote.
    pub async fn local_projects(&self) -> Result<Vec<crate::projects::Project>> {
        self.shared.t3.projects().await
    }

    /// Adds this computer's T3 project `project` (its id, path or title) to the machine as T3
    /// Code's "Add to another machine" does: cloned from its remote, with its env files. Resolves
    /// once cloned.
    pub async fn add_project(&self, machine: &MachineRuntime, project: &str) -> Result<crate::projects::Project> {
        let project = self
            .local_projects()
            .await?
            .into_iter()
            .find(|p| p.id == project || p.path == project || p.title.eq_ignore_ascii_case(project))
            .ok_or_else(|| anyhow!("no project {project} with a git remote"))?;
        let (files, mut failed) = self.shared.t3.files_to_copy(&project).await?;
        failed.extend(machine.add_project(&project, files).await?);
        if !failed.is_empty() {
            self.shared.notify(
                format!("Some of {}'s files didn't reach {}", project.title, machine.record().name),
                failed.join("\n"),
            );
        }
        Ok(project)
    }

    /// Opens T3 Code's own "add backend" confirmation for this machine.
    pub fn pair(&self, machine: &MachineRuntime) -> Result<()> {
        let code = machine.auth.new_pairing_code();
        let pairing_url = format!("http://localhost:{}/pair#token={code}", machine.record().local_port);
        open_url(&format!("t3code://pair?pairingUrl={}", urlencoding::encode(&pairing_url)))
    }

    /// Refuses while work runs on the machine, unless `discard`. T3 Code offers no way to remove
    /// a backend from outside, so a paired machine ends with T3 Code in front and a note on what
    /// to remove there.
    pub async fn delete_machine(&self, machine: &MachineRuntime, discard: bool) -> Result<()> {
        // Boat can't report a deleted sandbox's usage: the last chance to count its tail.
        self.refresh_spend(machine).await;
        if !discard {
            machine.check_idle_before_delete().await?;
        }
        let record = {
            // Held until retired: a later wake then sees Missing, and none restores meanwhile.
            let _waking = machine.waking.lock().await;
            machine.retire();
            machine.cancel_login();
            // Read under the lock: a wake may have restored it onto a new sandbox.
            machine.record()
        };
        let id = record.id.as_str();
        // Its OneCLI session is over with it: ended until OneCLI confirms, and given up before
        // the machine leaves the saved state.
        if let Some(session) = record.onecli.as_ref().and_then(|on| on.session.as_ref()) {
            self.shared.onecli.end_later(&session.id);
        }
        // The reaper deletes them on Boat, saved with the state below, until Boat confirms each
        // gone. The snapshot exists only if the machine ever slept with this app's watchdog.
        let snapshot = provision::snapshot_name(&record.name, &record.id);
        self.doomed.lock().unwrap().push(Doomed { sandbox: Some(record.sandbox_id.clone()), snapshot: Some(snapshot) });
        let running = {
            let mut machines = self.machines.write().unwrap();
            let idx = machines.iter().position(|r| r.machine.id() == id);
            idx.map(|i| machines.remove(i))
        };
        if let Some(r) = running {
            r.tasks.iter().for_each(JoinHandle::abort);
        }
        self.retired_ports.lock().unwrap().push(record.local_port);
        // Saved before the slow part: a quit meanwhile must not bring back a machine with no dir.
        self.shared.persist();
        self.shared.changed();
        self.reaper.notify_one();
        let _ = std::fs::remove_dir_all(machine.dir());
        if let Err(e) = self.shared.t3.unlink(&record.environment_id).await {
            tracing::warn!("unlinking {id} from T3 Code: {e:#}");
        }
        if !record.client_tokens.is_empty() {
            self.shared.notify(
                format!("Remove {} from T3 Code", record.name),
                "T3 Code still lists it. Remove it there under Settings → Environments.",
            );
            let _ = self.shared.t3.activate();
        }
        Ok(())
    }

    pub fn views(&self) -> Vec<MachineView> {
        let mut views: Vec<MachineView> = self.machines().iter().map(|m| view(m)).collect();
        for c in self.creating.lock().unwrap().iter() {
            views.push(MachineView {
                id: String::new(),
                name: c.name.clone(),
                size: String::new(),
                state: MachineState::Creating,
                detail: c.step.clone(),
                wake_error: None,
                countdown: None,
                paired: false,
                agents: Vec::new(),
                needs_sign_in: false,
                login: None,
                t3_version: String::new(),
                projects: Vec::new(),
                keep_awake_until: None,
                keep_awake_forever: false,
                waiting: false,
                connect: false,
                onecli: None,
            });
        }
        views
    }

    /// Totals count every sandbox spent on this month, those of deleted machines and those a
    /// restore replaced included.
    pub fn costs(&self) -> Costs {
        let (day, month) = periods(chrono::Local::now());
        let starts = self.starts.lock().unwrap().clone();
        let mut costs =
            Costs { starts_today: starts.used_today, starts_limit: starts.limit_today, ..Costs::default() };
        for spend in self.spend.lock().unwrap().values() {
            let u = usage(spend, day, month);
            costs.today += u.today;
            costs.month += u.month;
        }
        costs
    }

    fn usage(&self, machine: &MachineRuntime) -> MachineUsage {
        let (day, month) = periods(chrono::Local::now());
        let id = machine.id();
        let mut total = MachineUsage::default();
        for spend in self.spend.lock().unwrap().values().filter(|s| s.machine == id) {
            let u = usage(spend, day, month);
            total.today += u.today;
            total.month += u.month;
            total.awake_secs_today += u.awake_secs_today;
        }
        total
    }

    /// Looks up the spend of the machine's current sandbox. A failed lookup keeps the last known
    /// figures, never a fake zero.
    async fn refresh_spend(&self, machine: &MachineRuntime) {
        if machine.power() == Power::Missing {
            return;
        }
        let boat = &self.shared.boat;
        let sandbox = machine.sandbox_id();
        // Before the lookup: one a stop overtakes must not pass for its final figures. Its
        // periods from the same instant, or one spanning midnight files under the day before.
        let now = chrono::Local::now();
        let at = now.timestamp();
        let (day, month) = periods(now);
        let Ok((today, this_month)) = tokio::try_join!(boat.usage_since(&sandbox, day), boat.usage_since(&sandbox, month))
        else {
            return;
        };
        let spend = Spend {
            machine: machine.id(),
            at,
            day,
            today: today.dollars,
            awake_secs_today: today.seconds,
            month: this_month.dollars,
        };
        // A slower lookup that started earlier must not overwrite a newer one's figures.
        let mut all = self.spend.lock().unwrap();
        if all.get(&sandbox).is_none_or(|s| s.at <= at) {
            all.insert(sandbox, spend);
        }
    }

    pub async fn refresh_costs(&self) {
        let boat = &self.shared.boat;
        for m in self.machines() {
            // Stopped since the last lookup: it spent nothing since.
            let settled = m.power() == Power::Stopped
                && m.stopped_at().is_some_and(|stop| {
                    self.spend.lock().unwrap().get(&m.sandbox_id()).is_some_and(|s| s.at > stop.timestamp())
                });
            if !settled {
                self.refresh_spend(&m).await;
            }
        }
        let (_, month) = periods(chrono::Local::now());
        self.spend.lock().unwrap().retain(|_, s| s.day >= month);
        if let Ok(starts) = boat.starts().await {
            *self.starts.lock().unwrap() = starts;
        }
        *self.costs_at.lock().unwrap() = Some(Instant::now());
        self.shared.persist();
        self.shared.changed();
    }
}

/// "at 14:30" today, "Tue 14:30" on another day.
fn local_time(t: chrono::DateTime<chrono::Utc>) -> String {
    let t = t.with_timezone(&chrono::Local);
    if t.date_naive() == chrono::Local::now().date_naive() {
        t.format("at %H:%M").to_string()
    } else {
        t.format("%a %H:%M").to_string()
    }
}

/// Starts of `now`'s local day and month, unix seconds.
fn periods(now: chrono::DateTime<chrono::Local>) -> (i64, i64) {
    use chrono::{Datelike, Local, TimeZone};
    let start = |day| {
        Local
            .with_ymd_and_hms(now.year(), now.month(), day, 0, 0, 0)
            .single()
            .map(|t| t.timestamp())
            .unwrap_or_default()
    };
    (start(now.day()), start(1))
}

/// What `spend` counts toward the periods starting at `day` and `month`: nothing for a period
/// that began after its lookup.
fn usage(spend: &Spend, day: i64, month: i64) -> MachineUsage {
    let today = spend.day >= day;
    MachineUsage {
        today: if today { spend.today } else { 0.0 },
        month: if spend.day >= month { spend.month } else { 0.0 },
        awake_secs_today: if today { spend.awake_secs_today } else { 0 },
    }
}

/// What the details view (and agents) show about one machine, beyond its MachineView.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineDetails {
    pub id: String,
    pub cost_today: f64,
    pub cost_month: f64,
    pub awake_secs_today: u64,
    pub created_at: i64,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentLogin {
    /// T3's provider instance id: what sign_in_agent takes.
    pub instance_id: String,
    pub name: String,
    pub signed_in: bool,
    /// t3boat can sign it in there.
    pub can_sign_in: bool,
}

impl App {
    /// Never wakes the machine.
    pub fn details(&self, machine: &str) -> Result<MachineDetails> {
        let machine = self.machine(machine)?;
        let usage = self.usage(&machine);
        Ok(MachineDetails {
            id: machine.id(),
            cost_today: usage.today,
            cost_month: usage.month,
            awake_secs_today: usage.awake_secs_today,
            created_at: machine.record().created_at,
        })
    }

    /// Brings T3 Code forward on `thread`, or just to the front; an unpaired machine gets the
    /// "add backend" dialog instead.
    pub fn open_in_t3(&self, machine: &MachineRuntime, thread: Option<&str>) -> Result<()> {
        let record = machine.record();
        if record.client_tokens.is_empty() {
            return self.pair(machine);
        }
        match thread {
            Some(thread) => self.shared.t3.open_thread(&record.environment_id, thread),
            None => self.shared.t3.activate(),
        }
    }
}

/// OneCLI: Claude on a machine runs through a OneCLI agent session, so the machine holds the
/// session's token and no key of the user's (`machine::onecli`).
impl App {
    /// OneCLI as Settings shows it. Asks the user's CLI, which asks OneCLI.
    pub async fn onecli(&self) -> OnecliView {
        let mut view = OnecliView { connected: self.shared.onecli.link(), ..OnecliView::default() };
        let Ok(cli) = self.shared.onecli.cli() else {
            return view;
        };
        view.installed = true;
        match cli.account().await {
            Ok(Some(account)) => {
                view.account = Some(account);
                match cli.vaults().await {
                    Ok(vaults) => view.vaults = vaults,
                    Err(e) => view.error = Some(onecli::plain(&e)),
                }
            }
            Ok(None) => {}
            Err(e) => view.error = Some(onecli::plain(&e)),
        }
        view
    }

    /// Connects OneCLI on `vault` (its id or name; none: the only one the sign-in reaches).
    /// Machines created from now on are put on it. With another vault connected before, the
    /// machines on OneCLI move to this one as they run.
    pub async fn connect_onecli(&self, vault: Option<&str>) -> Result<OnecliLink> {
        let cli = self.shared.onecli.cli()?;
        let vaults = cli.vaults().await?;
        let vault = match vault {
            Some(v) => vaults
                .iter()
                .find(|x| x.id == v || x.name.eq_ignore_ascii_case(v))
                .ok_or_else(|| anyhow!("your OneCLI sign-in reaches no vault {v}"))?,
            None => match vaults.as_slice() {
                [only] => only,
                [] => bail!("your OneCLI sign-in reaches no vault"),
                _ => bail!("choose one of your OneCLI vaults"),
            },
        };
        let link = OnecliLink { vault: vault.id.clone(), vault_name: vault.name.clone() };
        self.shared.onecli.set_link(Some(link.clone()));
        self.shared.persist();
        self.shared.changed();
        Ok(link)
    }

    /// Disconnects OneCLI: every machine comes off it. Their sessions are ended at once, asleep
    /// or not; a machine's settings are removed when it next runs. The CLI stays signed in: the
    /// sign-in is the user's, and other tools' too.
    pub async fn disconnect_onecli(&self) {
        self.shared.onecli.set_link(None);
        for machine in self.machines() {
            machine.leave_onecli().await;
        }
        self.shared.persist();
        self.shared.changed();
    }

    /// Runs OneCLI's browser sign-in: opens its page and resolves true once the user confirmed
    /// there, which the CLI waits five minutes for, or false when it was cancelled. Meanwhile
    /// `onecli_sign_in` has the code that page must show. Only for a CLI that is signed out:
    /// signing in again would replace the device key the user already has. The key it asks for
    /// may only start agent sessions. A page that cannot be opened ends it: the panel shows the
    /// code, never the link, so the sign-in could only run out.
    pub async fn sign_in_onecli(&self) -> Result<bool> {
        let Ok(_one) = self.onecli_signing_in.try_lock() else {
            bail!("a OneCLI sign-in already waits in the browser");
        };
        let cli = self.shared.onecli.cli()?;
        if cli.account().await?.is_some() {
            bail!("OneCLI is signed in already");
        }
        let (sign_in, pending) = cli.start_sign_in().await?;
        if open_url(&sign_in.url).is_err() {
            bail!("could not open OneCLI's sign-in page: run `onecli login` in a terminal instead");
        }
        /// Shown until it is confirmed or given up, or the call that waits on it is dropped.
        struct Shown<'a>(&'a App);
        impl Drop for Shown<'_> {
            fn drop(&mut self) {
                *self.0.onecli_sign_in.lock().unwrap() = None;
                self.0.shared.changed();
            }
        }
        *self.onecli_sign_in.lock().unwrap() = Some(sign_in);
        let _shown = Shown(self);
        self.shared.changed();
        // Cancelled, the CLI that waits goes with its call.
        tokio::select! {
            confirmed = pending.wait() => confirmed.map(|()| true),
            _ = self.onecli_sign_in_cancel.notified() => Ok(false),
        }
    }

    /// Gives up the sign-in that waits in the browser: its call resolves false.
    pub fn cancel_onecli_sign_in(&self) {
        self.onecli_sign_in_cancel.notify_waiters();
    }

    /// Opens a vault's services page in the OneCLI dashboard.
    pub async fn open_onecli_vault(&self, vault: &str) -> Result<()> {
        let account = self.shared.onecli.cli()?.account().await?.context("OneCLI is signed out")?;
        let dashboard = account.dashboard.context("this OneCLI sign-in has no dashboard t3boat knows")?;
        open_url(&onecli::vault_services_url(&dashboard, vault))
    }

    /// Signs out of OneCLI: disconnects the vault first (every machine comes off it, its session
    /// ended), then signs the CLI out when it is signed in.
    pub async fn sign_out_onecli(&self) -> Result<()> {
        if self.shared.onecli.link().is_some() {
            self.disconnect_onecli().await;
        }
        let cli = self.shared.onecli.cli()?;
        if cli.account().await?.is_some() {
            cli.sign_out().await?;
        }
        self.shared.changed();
        Ok(())
    }

    /// The sign-in that waits to be confirmed in the browser.
    pub fn onecli_sign_in(&self) -> Option<onecli::SignIn> {
        self.onecli_sign_in.lock().unwrap().clone()
    }

    /// Ends the OneCLI sessions given up until OneCLI confirms each over: one left live keeps
    /// its token working until it runs out. The user is told once of one that stays pending.
    async fn end_sessions(self: Arc<Self>) {
        let mut failing: Option<(Instant, bool)> = None;
        loop {
            let mut failed = None;
            for id in self.shared.onecli.ending() {
                let ended = match self.shared.onecli.cli() {
                    Ok(cli) => cli.end_session(&id).await,
                    Err(e) => Err(e),
                };
                match ended {
                    Ok(()) => {
                        self.shared.onecli.ended(&id);
                        self.shared.persist();
                    }
                    Err(e) => {
                        tracing::warn!("ending OneCLI session {id}: {e:#}");
                        failed = Some(onecli::plain(&e));
                    }
                }
            }
            let Some(why) = failed else {
                failing = None;
                self.shared.onecli.gave_up.notified().await;
                continue;
            };
            let (since, told) = failing.get_or_insert((Instant::now(), false));
            if !*told && since.elapsed() >= REAP_WARN {
                *told = true;
                self.shared.notify(
                    "A OneCLI session couldn't be ended",
                    format!("{why}\nt3boat keeps trying. It runs out by itself within 30 days; you can end it sooner in OneCLI."),
                );
            }
            tokio::select! {
                _ = self.shared.onecli.gave_up.notified() => {}
                _ = tokio::time::sleep(REAP_RETRY) => {}
            }
        }
    }
}

fn view(m: &MachineRuntime) -> MachineView {
    let r = m.record();
    let agents = m.cache.lock().unwrap().agents();
    let watchdog = m.watchdog_status();
    let mut countdown = None;
    let mut count_down = |template, secs, from| {
        let c = Countdown::new(template, secs, from);
        let text = c.text(secs);
        countdown = Some(c);
        text
    };
    use MachineState::*;
    let (state, detail) = match (m.power(), &watchdog) {
        (Power::Missing, _) => (Missing, "Deleted on Boat".to_owned()),
        (Power::Running, Some(w)) if w.agents_unknown => (Working, "T3 not answering · stays up 30m max".to_owned()),
        (Power::Running, Some(w)) if w.cpu_busy => (Working, "Working · busy CPU".to_owned()),
        (Power::Running, Some(w)) if w.busy => (Working, working_line(w.working_threads, w.working_subagents)),
        (Power::Running, Some(w)) if w.phase == WatchdogPhase::Active && w.keep_awake_forever => {
            (Idle, "Awake until you stop it".to_owned())
        }
        (Power::Running, Some(w)) if w.phase == WatchdogPhase::Active && w.keep_awake_secs > 0 => {
            (Idle, count_down("Kept awake · {left} left", w.keep_awake_secs, w.received))
        }
        (Power::Running, Some(w)) if w.phase == WatchdogPhase::Active && w.work_due => {
            let due = w.next_due_at.and_then(chrono::DateTime::from_timestamp_millis);
            (Idle, due.map_or("Idle · scheduled work due".to_owned(), |t| format!("Idle · scheduled work {}", local_time(t))))
        }
        (Power::Running, Some(w)) if w.phase == WatchdogPhase::Active => {
            let left = w.sleep_after_secs.saturating_sub(w.idle_secs);
            let template = if w.waiting_threads > 0 { "Waiting on you · sleeps in {left}" } else { "Idle · sleeps in {left}" };
            (Idle, count_down(template, left, w.received))
        }
        (Power::Running, Some(_)) | (Power::Stopping, _) => (Sleeping, "Going to sleep".to_owned()),
        (Power::Running, None) => (Idle, "Running".to_owned()),
        (Power::Starting, _) => (Waking, "Waking up".to_owned()),
        (Power::Stopped, _) => match m.scheduled_wake() {
            Some(due) => (Asleep, format!("Asleep · wakes {} for scheduled work", local_time(due))),
            None => (Asleep, "Asleep".to_owned()),
        },
        (Power::Unknown, _) => (Unknown, "Checking".to_owned()),
    };
    let running_watchdog = watchdog.as_ref().filter(|_| m.power() == Power::Running);
    MachineView {
        id: r.id.clone(),
        name: r.name.clone(),
        size: r.size.clone(),
        state,
        detail,
        // Waking again, the last failure is no news; gone, it is beside the point.
        wake_error: m.wake_error().filter(|_| !m.is_waking() && m.power() != Power::Missing),
        countdown,
        paired: !r.client_tokens.is_empty(),
        agents: agents
            .iter()
            .filter(|a| matches!(a.status.as_str(), "authenticated" | "unauthenticated"))
            .map(|a| AgentLogin {
                instance_id: a.instance_id.clone(),
                name: a.name.clone(),
                signed_in: a.status == "authenticated",
                can_sign_in: signin::Agent::from_instance(&a.instance_id).is_some(),
            })
            .collect(),
        needs_sign_in: signin::needs_sign_in(&agents),
        login: m.login_view(),
        t3_version: r.t3_version.clone(),
        projects: m.projects(),
        keep_awake_until: running_watchdog
            .filter(|w| w.keep_awake_secs > 0)
            .map(|w| unix_ms_after(w.received, w.keep_awake_secs)),
        keep_awake_forever: running_watchdog.is_some_and(|w| w.keep_awake_forever),
        waiting: running_watchdog.is_some_and(|w| w.waiting_threads > 0),
        connect: r.connect,
        onecli: m.onecli_state().map(|(state, error)| OnecliStatus { state, error }),
    }
}

/// The UI's rule: `^[a-z0-9][a-z0-9-]{0,31}$`.
fn valid_name(name: &str) -> bool {
    let ok = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    name.len() <= 32 && name.starts_with(ok) && name.chars().all(|c| ok(c) || c == '-')
}

/// "Working · 2 threads · 3 subagents".
fn working_line(threads: u32, subagents: u32) -> String {
    let count = |n: u32, one: &str| match n {
        0 => None,
        1 => Some(format!("1 {one}")),
        n => Some(format!("{n} {one}s")),
    };
    std::iter::once("Working".to_owned())
        .chain(count(threads, "thread"))
        .chain(count(subagents, "subagent"))
        .collect::<Vec<_>>()
        .join(" · ")
}

/// "42s", "4m", "1h 5m"; minutes round up. The UI's `timeLeft` matches it.
fn human_secs(s: u64) -> String {
    let m = s.div_ceil(60);
    match (s, m) {
        (0..60, _) => format!("{s}s"),
        (_, 0..60) => format!("{m}m"),
        _ => format!("{}h {}m", m / 60, m % 60),
    }
}

/// On Linux through GLib, as `gio open` does: `xdg-open` outside GNOME and KDE takes a scheme
/// with a digit in it, like `t3code:`, for a file name.
#[cfg(target_os = "linux")]
pub fn open_url(url: &str) -> Result<()> {
    use gtk::gio;
    gio::AppInfo::launch_default_for_uri(url, None::<&gio::AppLaunchContext>)
        .map_err(|e| anyhow::anyhow!("could not open {url}: {e}"))
}

#[cfg(not(target_os = "linux"))]
pub fn open_url(url: &str) -> Result<()> {
    let status = if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(url).status()
    } else {
        // No shell: `cmd /C start` would run anything after a `&` in the URL.
        std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).status()
    }?;
    if !status.success() {
        bail!("could not open {url}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn valid_name() {
        for ok in ["dev", "0", "a-b-", &"a".repeat(32)] {
            assert!(super::valid_name(ok), "{ok}");
        }
        for bad in ["", "-dev", "Dev", "my dev", "dév", &"a".repeat(33)] {
            assert!(!super::valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn spend_counts_only_in_its_periods() {
        let spend =
            crate::store::Spend { machine: "m".into(), at: 100, day: 100, today: 1.0, awake_secs_today: 60, month: 5.0 };
        let same_day = super::usage(&spend, 100, 0);
        assert_eq!((same_day.today, same_day.awake_secs_today, same_day.month), (1.0, 60, 5.0));
        let later_day = super::usage(&spend, 200, 0);
        assert_eq!((later_day.today, later_day.awake_secs_today, later_day.month), (0.0, 0, 5.0));
        let later_month = super::usage(&spend, 300, 300);
        assert_eq!((later_month.today, later_month.month), (0.0, 0.0));
    }

    /// A Boat CLI that logs each call. `list` fails while `list-down` exists; `bx_a` deletes once
    /// `up` exists, `bx_ghost` (never listed) always, `bx_stuck` (always listed) never.
    #[cfg(unix)]
    const FLAKY_BOAT: &str = r#"#!/bin/sh
d=$(dirname "$0"); shift
echo "$*" >> "$d/log"
case "$1" in
  list) [ -f "$d/list-down" ] && exit 1
    a='{"id":"bx_a","state":"running"},'; [ -f "$d/bx_a-gone" ] && a=
    echo "{\"pageInfo\":{\"hasMore\":false},\"sandboxes\":[$a{\"id\":\"bx_stuck\",\"state\":\"error\"}]}" ;;
  delete) case "$2" in
    bx_a) [ -f "$d/up" ] || { echo 'Boat is down' >&2; exit 1; }; touch "$d/bx_a-gone" ;;
    bx_ghost|bx_new) ;;
    *) echo 'Boat is down' >&2; exit 1 ;;
  esac; echo '{}' ;;
  snapshots) a='{"name":"snap-a"},'; [ -f "$d/snap-a-rm" ] && a=
    echo "{\"named\":[$a{\"name\":\"snap-b\"}]}" ;;
  snapshot) touch "$d/$3-rm"; echo '{"status":"deleted"}' ;;
  *) exit 1 ;;
esac
"#;

    #[cfg(unix)]
    async fn until(what: &str, done: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// What a quit left to delete is deleted at the next launch, kept through refused deletes and
    /// failed lists, and dropped only once Boat's list confirms it gone after a delete, even one
    /// the list never showed. A pair's snapshot waits for its own sandbox only, a sandbox for a
    /// save of it. A create the quit interrupted goes with the snapshot its watchdog may have saved.
    #[cfg(unix)]
    #[tokio::test]
    async fn reaper_deletes_until_boat_confirms() {
        use crate::store::Doomed;
        use std::os::unix::fs::PermissionsExt;
        let pair = |sandbox: Option<&str>, snapshot: Option<&str>| Doomed {
            sandbox: sandbox.map(Into::into),
            snapshot: snapshot.map(Into::into),
        };
        let dir = std::env::temp_dir().join(format!("t3boat-reaper-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("boat");
        std::fs::write(&bin, FLAKY_BOAT).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(dir.join("list-down"), "").unwrap();
        let store = crate::store::Store::new(&dir);
        let (events, _rx) = tokio::sync::mpsc::unbounded_channel();
        let launch = || {
            let t3 = crate::t3desktop::T3Desktop::at(dir.join("t3"));
            super::App::new(crate::boat::Boat::at(bin.clone()), t3, dir.clone(), events.clone()).unwrap()
        };

        // The launch that quits: two deleted machines and a create past its sandbox. Its reaper
        // starts with nothing to do and is never woken.
        let quit = launch();
        quit.doomed.lock().unwrap().extend([pair(Some("bx_a"), Some("snap-a")), pair(Some("bx_stuck"), Some("snap-b"))]);
        let port = super::FIRST_PORT;
        quit.creating.lock().unwrap().push(super::Creating { name: "new".into(), step: String::new(), port, sandbox: Some("bx_new".into()) });
        quit.save();
        // `pendingSandboxes` as an older state file has it.
        let mut state: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap()).unwrap();
        state["pendingSandboxes"] = serde_json::json!(["bx_ghost"]);
        std::fs::write(dir.join("state.json"), state.to_string()).unwrap();

        let app = launch();
        let doomed = || app.doomed.lock().unwrap().clone();
        let log = || std::fs::read_to_string(dir.join("log")).unwrap_or_default();
        let ran = |call: &str| log().lines().any(|l| l == call);

        // Launch pass: the sandbox list fails, every delete still runs, nothing is dropped.
        until("the first pass", || ran("delete bx_ghost --yes")).await;
        for call in ["delete bx_a --yes", "delete bx_stuck --yes", "delete bx_new --yes"] {
            assert!(ran(call), "{call} despite the failed list");
        }
        assert!(!log().contains("snapshot rm"), "snapshots wait for their sandboxes");
        let all = vec![
            pair(Some("bx_a"), Some("snap-a")),
            pair(Some("bx_stuck"), Some("snap-b")),
            pair(Some("bx_new"), Some("t3boat-new-bx-new")),
            pair(Some("bx_ghost"), None),
        ];
        assert_eq!(doomed(), all, "all kept after refused deletes and a failed list");
        app.save();
        assert_eq!(store.load().unwrap().doomed, all, "saved for the next launch");

        // Boat is back: the list confirms the two sandboxes it never showed, so the interrupted
        // create's snapshot goes now; `bx_a` is deleted now.
        std::fs::remove_file(dir.join("list-down")).unwrap();
        std::fs::write(dir.join("up"), "").unwrap();
        app.reaper.notify_one();
        until("ghost and new confirmed", || doomed().len() == 3).await;
        assert_eq!(doomed()[2], pair(None, Some("t3boat-new-bx-new")));
        assert!(ran("snapshot rm t3boat-new-bx-new"));
        assert!(dir.join("bx_a-gone").exists());
        assert!(!ran("snapshot rm snap-a"), "kept until Boat's list confirms its sandbox gone");

        // `bx_a` confirmed: its snapshot goes, though `bx_stuck` still holds its own. The list
        // confirms the snapshot it never showed.
        app.reaper.notify_one();
        let stuck = pair(Some("bx_stuck"), Some("snap-b"));
        until("bx_a and the new snapshot confirmed", || doomed() == [pair(None, Some("snap-a")), stuck.clone()]).await;
        assert!(ran("snapshot rm snap-a"));
        app.reaper.notify_one();
        until("snap-a confirmed", || doomed().len() == 1).await;
        assert_eq!(doomed(), [stuck]);
        assert!(!ran("snapshot rm snap-b"), "a stuck sandbox holds back its own snapshot");

        // A sandbox whose snapshot is being saved waits for the save.
        app.shared.saving.lock().unwrap().insert("bx_saving".into());
        app.doomed.lock().unwrap().push(pair(Some("bx_saving"), Some("snap-s")));
        app.reap_pass(&mut super::HashMap::new()).await;
        assert!(!ran("delete bx_saving --yes"), "deleted only once its save ends");
        app.shared.saving.lock().unwrap().clear();
        app.reap_pass(&mut super::HashMap::new()).await;
        assert!(ran("delete bx_saving --yes"));
        app.doomed.lock().unwrap().retain(|d| d.sandbox.as_deref() != Some("bx_saving"));
        app.save();
        assert_eq!(store.load().unwrap().doomed, doomed());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
