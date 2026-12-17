//! Thin wrapper over the user's own OneCLI CLI (https://onecli.sh). Uses its existing sign-in;
//! never stores a OneCLI key. An agent session's token passes through here once, on its way to
//! the machine the session is for.

use crate::process::command;
use crate::store::OnecliLink;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::process::{Child, ChildStderr};
use tokio::sync::Notify;

/// How long a machine's session lasts from its start, and from each wake that extends it.
const SESSION_LIFE: &str = "30d";
/// A OneCLI sign-in link lasts five minutes; the CLI gives up by itself then.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(5 * 60 + 30);
/// For the CLI to ask the server for a sign-in and print its code and link.
const SIGN_IN_START_TIMEOUT: Duration = Duration::from_secs(30);
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
pub struct OneCli {
    bin: PathBuf,
}

/// Who the CLI is signed in as.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Account {
    pub email: Option<String>,
    pub organization: Option<String>,
    /// This computer's name in OneCLI, when the sign-in is one that only starts agent sessions
    /// (`onecli login --use-only`): that one names a device and no person.
    pub device: Option<String>,
    /// Where the sign-in's dashboard is, its organization's pages: none when it can't be told.
    #[serde(skip)]
    pub dashboard: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all(serialize = "camelCase"))]
pub struct Vault {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub service_count: u64,
}

/// A started agent session. Its token is handed out once and kept nowhere on this computer.
#[derive(Clone, PartialEq, Eq)]
pub struct Session {
    pub id: String,
    pub token: String,
    /// The gateway's address, as the CLI names it: `https://gateway.onecli.sh:443`.
    pub gateway: String,
}

/// The token never reaches a log.
impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session").field("id", &self.id).field("gateway", &self.gateway).finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Extended {
    Extended,
    /// Someone ended it in OneCLI. An ended session never comes back.
    Ended,
    /// It ran past its end, or OneCLI no longer lists it.
    RanOut,
}

/// A browser sign-in the CLI waits on: the page that completes it and the code that page shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignIn {
    pub url: String,
    pub code: Option<String>,
}

/// The CLI, waiting for the person to confirm in the browser.
pub struct PendingSignIn {
    child: Child,
    lines: Lines<BufReader<ChildStderr>>,
    said: String,
}

impl OneCli {
    /// Finds the CLI the OneCLI installer puts in `~/.local/bin`, else on PATH.
    pub fn locate() -> Option<Self> {
        let exe = if cfg!(windows) { "onecli.exe" } else { "onecli" };
        let installed = dirs::home_dir().map(|h| h.join(".local").join("bin").join(exe));
        installed
            .filter(|p| p.is_file())
            .or_else(|| which::which("onecli").ok())
            .map(|bin| Self { bin })
    }

    #[cfg(test)]
    pub fn at(bin: PathBuf) -> Self {
        Self { bin }
    }

    /// A call of the CLI that asks nobody, updates nothing and writes no agent skill.
    fn call(&self, args: &[&str]) -> tokio::process::Command {
        let mut cmd = command(&self.bin);
        cmd.args(args)
            .arg("--json")
            .env("ONECLI_UPDATE", "off")
            .env("ONECLI_SKILL", "off")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        cmd
    }

    /// Runs the CLI and returns its answer: one JSON value on stdout.
    async fn run(&self, args: &[&str]) -> Result<Value> {
        // Only the subcommand goes into errors: arguments can hold names.
        let sub = args.iter().take(2).copied().collect::<Vec<_>>().join(" ");
        let out = tokio::time::timeout(CALL_TIMEOUT, self.call(args).output())
            .await
            .map_err(|_| anyhow!("onecli {sub} timed out"))?
            .with_context(|| format!("running onecli {sub}"))?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        if !out.status.success() {
            return Err(Refusal::new(&sub, &stdout, &String::from_utf8_lossy(&out.stderr)).into());
        }
        serde_json::from_str(stdout.trim()).with_context(|| format!("onecli {sub} printed no JSON"))
    }

    /// Who the CLI is signed in as; none when it is signed out.
    pub async fn account(&self) -> Result<Option<Account>> {
        match self.run(&["whoami"]).await {
            Ok(v) => Ok(Some(Account {
                email: v["email"].as_str().map(str::to_owned),
                organization: v["organization"]["name"].as_str().map(str::to_owned),
                device: v["identity"]["name"].as_str().map(str::to_owned),
                dashboard: dashboard(v["api"].as_str(), v["organization"]["id"].as_str()),
            })),
            Err(e) if refused(&e, "AUTH_REQUIRED") => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The vaults the sign-in reaches.
    pub async fn vaults(&self) -> Result<Vec<Vault>> {
        Ok(serde_json::from_value(self.run(&["vaults", "list"]).await?)?)
    }

    /// Signs this computer's CLI out: its device key is revoked and the device's sessions end.
    pub async fn sign_out(&self) -> Result<()> {
        self.run(&["logout"]).await.map(|_| ())
    }

    /// Starts an agent session for a machine, for all the vault's services.
    pub async fn start_session(&self, vault: &str, name: &str) -> Result<Session> {
        let v = self
            .run(&[
                "sessions", "create", "--vault", vault, "--services", "all", "--provider", "boat", "--kind", "claude",
                "--name", name, "--for", SESSION_LIFE,
            ])
            .await?;
        let field = |key: &str| v[key].as_str().map(str::to_owned).ok_or_else(|| anyhow!("onecli sessions create returned no {key}"));
        Ok(Session { id: field("id")?, token: field("token")?, gateway: field("gateway")? })
    }

    /// Moves a live session's end to a full life from now. OneCLI refuses one that is over the
    /// same way whether someone ended it or it ran out, so its status tells which.
    pub async fn extend_session(&self, id: &str) -> Result<Extended> {
        match self.run(&["sessions", "extend", id, "--for", SESSION_LIFE]).await {
            Ok(_) => Ok(Extended::Extended),
            Err(e) if refused(&e, "NOT_FOUND") => Ok(Extended::RanOut),
            Err(e) if refused(&e, "CONFLICT") => match self.run(&["sessions", "get", id]).await {
                Ok(v) if v["status"] == "ended" => Ok(Extended::Ended),
                Ok(_) => Ok(Extended::RanOut),
                Err(e) if refused(&e, "NOT_FOUND") => Ok(Extended::RanOut),
                Err(e) => Err(e),
            },
            Err(e) => Err(e),
        }
    }

    /// Ends a session: its token stops working at once. One that is over already is fine.
    pub async fn end_session(&self, id: &str) -> Result<()> {
        match self.run(&["sessions", "end", id, "--yes"]).await {
            Ok(_) => Ok(()),
            Err(e) if refused(&e, "NOT_FOUND") => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Starts a browser sign-in for a device key that only starts agent sessions. Only for a CLI
    /// that is signed out: signing in again replaces the device key the person already has.
    /// The caller opens the page: the CLI is told not to.
    pub async fn start_sign_in(&self) -> Result<(SignIn, PendingSignIn)> {
        let mut child = self
            .call(&["login", "--use-only", "--no-open"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("running onecli login")?;
        let stderr = child.stderr.take().ok_or_else(|| anyhow!("onecli login has no output"))?;
        let mut pending = PendingSignIn { child, lines: BufReader::new(stderr).lines(), said: String::new() };
        let sign_in = tokio::time::timeout(SIGN_IN_START_TIMEOUT, pending.sign_in())
            .await
            .map_err(|_| anyhow!("onecli login did not start"))??;
        Ok((sign_in, pending))
    }
}

impl PendingSignIn {
    /// Reads the note the CLI prints: the code alone on an indented line, then the link.
    async fn sign_in(&mut self) -> Result<SignIn> {
        let mut code = None;
        while let Some(line) = self.lines.next_line().await? {
            let word = line.trim();
            if word.starts_with("https://") || word.starts_with("http://") {
                return Ok(SignIn { url: word.to_owned(), code });
            }
            if line.starts_with("    ") && is_code(word) {
                code = Some(word.to_owned());
            }
            self.note(&line);
        }
        Err(Refusal::new("login", "", &self.said).into())
    }

    fn note(&mut self, line: &str) {
        self.said.push_str(line);
        self.said.push('\n');
    }

    /// Waits until the person confirmed in the browser and the CLI stored its device key.
    pub async fn wait(mut self) -> Result<()> {
        let finished = async {
            while let Some(line) = self.lines.next_line().await? {
                self.note(&line);
            }
            anyhow::Ok(self.child.wait().await?)
        };
        let status = tokio::time::timeout(SIGN_IN_TIMEOUT, finished)
            .await
            .map_err(|_| anyhow!("the OneCLI sign-in was not confirmed in time"))??;
        if !status.success() {
            return Err(Refusal::new("login", "", &self.said).into());
        }
        Ok(())
    }
}

/// A sign-in code as the approval page writes it: `3f9a-01bc`.
fn is_code(word: &str) -> bool {
    !word.is_empty() && word.len() <= 16 && word.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// What the app holds on OneCLI: the vault it is connected to, and the agent sessions it gave
/// up, which are ended until OneCLI confirms each over.
#[derive(Default)]
pub struct Connection {
    link: RwLock<Option<OnecliLink>>,
    /// Counts what machines must catch up with: the link changing, one put on or taken off.
    changes: AtomicU64,
    ending: Mutex<Vec<String>>,
    /// Started and not yet on a machine's record: saved with `ending`, so one whose start a quit
    /// cut short is ended at the next launch instead of living on with its token lost.
    starting: Mutex<Vec<String>>,
    /// A session was just given up.
    pub gave_up: Notify,
    /// Used instead of the installed CLI.
    #[cfg(test)]
    cli: Option<OneCli>,
}

impl Connection {
    pub fn new(link: Option<OnecliLink>, ending: Vec<String>) -> Self {
        Self { link: RwLock::new(link), ending: Mutex::new(ending), ..Self::default() }
    }

    #[cfg(test)]
    pub fn with_cli(link: Option<OnecliLink>, cli: OneCli) -> Self {
        Self { cli: Some(cli), ..Self::new(link, Vec::new()) }
    }

    /// The user's CLI. Looked for each time: it may be installed while the app runs.
    pub fn cli(&self) -> Result<OneCli> {
        #[cfg(test)]
        if let Some(cli) = &self.cli {
            return Ok(cli.clone());
        }
        OneCli::locate().ok_or_else(|| anyhow!(NOT_INSTALLED))
    }

    pub fn link(&self) -> Option<OnecliLink> {
        self.link.read().unwrap().clone()
    }

    pub fn set_link(&self, link: Option<OnecliLink>) {
        *self.link.write().unwrap() = link;
        self.touch();
    }

    /// Has every running machine look at its session now.
    pub fn touch(&self) {
        self.changes.fetch_add(1, Ordering::Relaxed);
    }

    pub fn changes(&self) -> u64 {
        self.changes.load(Ordering::Relaxed)
    }

    /// A session just started, until `recorded` or `end_later`.
    pub fn starting(&self, id: &str) {
        self.starting.lock().unwrap().push(id.to_owned());
    }

    /// A machine's record holds it now.
    pub fn recorded(&self, id: &str) {
        self.starting.lock().unwrap().retain(|s| s != id);
    }

    /// Gives a session up: it is ended until OneCLI confirms it over.
    pub fn end_later(&self, id: &str) {
        {
            let mut ending = self.ending.lock().unwrap();
            if !ending.iter().any(|s| s == id) {
                ending.push(id.to_owned());
            }
        }
        self.recorded(id);
        self.gave_up.notify_one();
    }

    pub fn ending(&self) -> Vec<String> {
        self.ending.lock().unwrap().clone()
    }

    /// OneCLI confirmed it over.
    pub fn ended(&self, id: &str) {
        self.ending.lock().unwrap().retain(|s| s != id);
    }

    /// Those still starting. A save reads them before the machines' records and `ending` after:
    /// one moves from here to a record or to `ending`, and from a record to `ending`, each added
    /// before it leaves, so a racing save finds it in one or both, never neither.
    pub fn unrecorded(&self) -> Vec<String> {
        self.starting.lock().unwrap().clone()
    }
}

const NOT_INSTALLED: &str = "OneCLI's command line tool isn't installed on this computer";

/// Where Claude sends its requests so the gateway adds the vault's Anthropic credential: the
/// gateway's address route for `api.anthropic.com`.
pub fn anthropic_base_url(gateway: &str) -> Result<String> {
    route(gateway, "api.anthropic.com")
}

/// Where Codex sends its requests so the gateway adds the vault's OpenAI credential: the
/// gateway's address route for `api.openai.com`, with the API's version, as OpenAI clients expect.
pub fn openai_base_url(gateway: &str) -> Result<String> {
    Ok(format!("{}/v1", route(gateway, "api.openai.com")?))
}

/// The gateway's route to `host`: the gateway adds the vault's credential for it.
fn route(gateway: &str, host_to: &str) -> Result<String> {
    let rest = gateway
        .strip_prefix("https://")
        .map(|host| ("https", host, ":443"))
        .or_else(|| gateway.strip_prefix("http://").map(|host| ("http", host, ":80")));
    let Some((scheme, host, default_port)) = rest else { bail!("OneCLI named a gateway that is no web address") };
    let host = host.trim_end_matches('/');
    let host = host.strip_suffix(default_port).unwrap_or(host);
    if host.is_empty() || !host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':')) {
        bail!("OneCLI named a gateway that is no host");
    }
    Ok(format!("{scheme}://{host}/r/{host_to}"))
}

/// OneCLI refused a command. Its own words, for the logs, are what it displays; the user reads
/// `plain`.
#[derive(Debug)]
pub struct Refusal {
    sub: String,
    /// From the error the CLI prints when no terminal reads it: `{"error":…,"code":…,"action":…}`.
    code: Option<String>,
    said: String,
}

impl Refusal {
    fn new(sub: &str, stdout: &str, stderr: &str) -> Self {
        let said = if stderr.trim().is_empty() { stdout.trim() } else { stderr.trim() };
        let error = said.lines().rev().find_map(|l| serde_json::from_str::<Value>(l.trim()).ok().filter(Value::is_object));
        let code = error.as_ref().and_then(|v| v["code"].as_str().map(str::to_owned));
        // The CLI's own sentence when it gave one: never a token, which it prints only on success.
        let said = error.and_then(|v| v["error"].as_str().map(str::to_owned)).unwrap_or_else(|| said.to_owned());
        Self { sub: sub.to_owned(), code, said }
    }

    /// What it means for the user. Codes from `onecli help exit-codes`.
    fn plain(&self) -> &'static str {
        match self.code.as_deref() {
            Some("AUTH_REQUIRED") => "You're signed out of OneCLI.",
            Some("NOT_FOUND") => "OneCLI no longer has this vault or session.",
            Some("FORBIDDEN") => "Your OneCLI sign-in may not do that on this vault.",
            Some("CLAIM_REQUIRED") => "Your OneCLI account waits to be claimed. Open OneCLI to finish it.",
            Some("CONFLICT") => "This OneCLI session is over.",
            _ => "OneCLI couldn't do that just now. Try again in a moment.",
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "onecli {} failed: {}", self.sub, self.said)
    }
}

impl std::error::Error for Refusal {}

/// OneCLI refused with this code.
fn refused(e: &anyhow::Error, code: &str) -> bool {
    e.downcast_ref::<Refusal>().is_some_and(|r| r.code.as_deref() == Some(code))
}

/// The dashboard pages of `org`, from the API the CLI signed in at: `api.<domain>` serves
/// `app.<domain>`. None for any other API (a local one), whose dashboard can't be told.
fn dashboard(api: Option<&str>, org: Option<&str>) -> Option<String> {
    let host = api?.strip_prefix("https://api.")?.trim_end_matches('/');
    Some(format!("https://app.{host}/o/{}", org?))
}

/// A vault's services page in the dashboard.
pub fn vault_services_url(dashboard: &str, vault: &str) -> String {
    format!("{dashboard}/v/{vault}/services")
}

/// An error as the user reads it: OneCLI's refusals in plain words, the rest as Boat's are.
pub fn plain(e: &anyhow::Error) -> String {
    if !e.chain().any(|c| c.downcast_ref::<Refusal>().is_some()) {
        return crate::boat::plain(e);
    }
    let part = |c: &(dyn std::error::Error + 'static)| c.downcast_ref::<Refusal>().map_or_else(|| c.to_string(), |r| r.plain().into());
    e.chain().map(part).collect::<Vec<_>>().join(": ")
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::{anthropic_base_url, plain, Account, Connection, Extended, OneCli, Session, SignIn, Vault};
    use std::os::unix::fs::PermissionsExt;

    /// Answers like the CLI does with no terminal: the answer on stdout, an error as one JSON
    /// object on stderr with exit code 2 (signed out), 3 (not found) or 4 (conflict).
    const FAKE: &str = r#"#!/bin/sh
d=$(dirname "$0")
echo "$* update=$ONECLI_UPDATE skill=$ONECLI_SKILL" >> "$d/log"
fail() { echo "{\"error\":\"$2\",\"code\":\"$1\",\"action\":\"onecli login\"}" >&2; exit "$3"; }
[ -f "$d/signed-out" ] && [ "$1" != login ] && fail AUTH_REQUIRED "you are not signed in" 2
case "$1 $2" in
  "whoami --json")
    [ -f "$d/use-only" ] && { echo '{"identity":{"id":"i1","kind":"device","name":"Sams-MacBook.local","vault_id":null,"expires_at":"2027-03-17T15:46:15.798Z"},"organization":{"id":"o1","name":"Acme","slug":"acme"},"api":"https://api.onecli.sh"}'; exit 0; }
    echo '{"id":"p1","email":"sam@acme.com","name":"Sam","organization":{"id":"o1","name":"Acme"},"api":"https://api.onecli.sh"}' ;;
  "vaults list") echo '[{"id":"v1","name":"Engineering","slug":"engineering","service_count":3},{"id":"v2","name":"Empty"}]' ;;
  "sessions create") echo '{"id":"s1","name":"t3boat","status":"live","token":"oc_agent_secret","gateway":"https://gateway.onecli.sh:443","api":"https://api.onecli.sh"}' ;;
  "sessions extend")
    [ "$3" = over ] && fail CONFLICT "This agent session is over. Start a new one." 4
    [ "$3" = ran-out ] && fail CONFLICT "This agent session is over. Start a new one." 4
    [ "$3" = gone ] && fail NOT_FOUND "No such agent session." 3
    [ "$3" = down ] && { echo "dial tcp: connection refused" >&2; exit 1; }
    echo '{"id":"s1","status":"live"}' ;;
  "sessions get")
    [ "$3" = ran-out ] && { echo '{"id":"ran-out","status":"expired"}'; exit 0; }
    echo "{\"id\":\"$3\",\"status\":\"ended\"}" ;;
  "sessions end")
    [ "$3" = gone ] && fail NOT_FOUND "No such agent session." 3
    echo '{"id":"s1","ended":true}' ;;
  "login --use-only")
    [ -f "$d/no-server" ] && fail ERROR "could not reach OneCLI" 1
    printf 'Open the sign-in link below. Check that the page shows this code:\n\n    3f9a-01bc\n\nSign-in link:\nhttps://app.onecli.sh/auth/cli?code=3f9a01bc5d2e4f6a8b7c9d0e1f2a3b4c\n' >&2
    [ -f "$d/expired" ] && fail AUTH_REQUIRED "the sign-in link expired or was already used" 2
    echo '{"signed_in":true}' ;;
  *) exit 1 ;;
esac
"#;

    pub(crate) fn fake(name: &str, flag: Option<&str>) -> (OneCli, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("t3boat-onecli-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("onecli");
        std::fs::write(&bin, FAKE).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        if let Some(flag) = flag {
            std::fs::write(dir.join(flag), "").unwrap();
        }
        (OneCli::at(bin), dir)
    }

    pub(crate) fn calls(dir: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(dir.join("log")).unwrap_or_default().lines().map(str::to_owned).collect()
    }

    #[tokio::test]
    async fn a_signed_in_cli_names_its_account_and_vaults() {
        let (onecli, dir) = fake("account", None);
        assert_eq!(
            onecli.account().await.unwrap(),
            Some(Account {
                email: Some("sam@acme.com".into()),
                organization: Some("Acme".into()),
                device: None,
                dashboard: Some("https://app.onecli.sh/o/o1".into()),
            })
        );
        assert_eq!(
            onecli.vaults().await.unwrap(),
            [
                Vault { id: "v1".into(), name: "Engineering".into(), service_count: 3 },
                Vault { id: "v2".into(), name: "Empty".into(), service_count: 0 },
            ]
        );
        // Every call asks for JSON and keeps the CLI from updating itself or writing its skill.
        assert_eq!(calls(&dir), ["whoami --json update=off skill=off", "vaults list --json update=off skill=off"]);
        let _ = std::fs::remove_dir_all(&dir);

        // A sign-in that only starts agent sessions names this computer and no person.
        let (onecli, dir) = fake("account-use-only", Some("use-only"));
        assert_eq!(
            onecli.account().await.unwrap(),
            Some(Account {
                email: None,
                organization: Some("Acme".into()),
                device: Some("Sams-MacBook.local".into()),
                dashboard: Some("https://app.onecli.sh/o/o1".into()),
            })
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_signed_out_cli_is_no_account_and_refuses_the_rest_in_plain_words() {
        let (onecli, dir) = fake("signed-out", Some("signed-out"));
        assert_eq!(onecli.account().await.unwrap(), None);
        let err = onecli.vaults().await.unwrap_err();
        assert_eq!(plain(&err), "You're signed out of OneCLI.");
        assert_eq!(err.to_string(), "onecli vaults list failed: you are not signed in");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_session_is_started_for_the_machine_and_its_token_stays_out_of_logs() {
        let (onecli, dir) = fake("session", None);
        let session = onecli.start_session("v1", "t3boat · dev box").await.unwrap();
        assert_eq!(
            session,
            Session { id: "s1".into(), token: "oc_agent_secret".into(), gateway: "https://gateway.onecli.sh:443".into() }
        );
        assert!(!format!("{session:?}").contains("oc_agent_secret"));
        assert_eq!(
            calls(&dir),
            ["sessions create --vault v1 --services all --provider boat --kind claude --name t3boat · dev box --for 30d --json update=off skill=off"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn extending_tells_an_ended_session_from_one_that_ran_out_and_from_a_failure() {
        let (onecli, dir) = fake("extend", None);
        assert_eq!(onecli.extend_session("s1").await.unwrap(), Extended::Extended);
        // OneCLI refuses both the same way: the session's status tells which.
        assert_eq!(onecli.extend_session("over").await.unwrap(), Extended::Ended);
        assert_eq!(onecli.extend_session("ran-out").await.unwrap(), Extended::RanOut);
        assert_eq!(onecli.extend_session("gone").await.unwrap(), Extended::RanOut);
        let err = onecli.extend_session("down").await.unwrap_err();
        assert!(err.to_string().contains("connection refused"), "{err}");
        assert_eq!(plain(&err), "OneCLI couldn't do that just now. Try again in a moment.");
        let calls = calls(&dir);
        assert_eq!(calls[0], "sessions extend s1 --for 30d --json update=off skill=off");
        assert_eq!(calls[2], "sessions get over --json update=off skill=off");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ending_a_session_that_is_already_gone_is_fine() {
        let (onecli, dir) = fake("end", None);
        onecli.end_session("s1").await.unwrap();
        onecli.end_session("gone").await.unwrap();
        assert_eq!(calls(&dir)[0], "sessions end s1 --yes --json update=off skill=off");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_sign_in_hands_over_its_page_and_code_then_waits_for_the_confirm() {
        let (onecli, dir) = fake("login", Some("signed-out"));
        let (sign_in, pending) = onecli.start_sign_in().await.unwrap();
        assert_eq!(
            sign_in,
            SignIn {
                url: "https://app.onecli.sh/auth/cli?code=3f9a01bc5d2e4f6a8b7c9d0e1f2a3b4c".into(),
                code: Some("3f9a-01bc".into()),
            }
        );
        pending.wait().await.unwrap();
        assert_eq!(calls(&dir), ["login --use-only --no-open --json update=off skill=off"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_sign_in_nobody_confirmed_or_that_never_started_fails_with_the_clis_words() {
        let (onecli, dir) = fake("login-expired", Some("expired"));
        let (_, pending) = onecli.start_sign_in().await.unwrap();
        let err = pending.wait().await.unwrap_err();
        assert_eq!(err.to_string(), "onecli login failed: the sign-in link expired or was already used");
        let _ = std::fs::remove_dir_all(&dir);

        let (onecli, dir) = fake("login-down", Some("no-server"));
        let err = onecli.start_sign_in().await.err().unwrap();
        assert_eq!(err.to_string(), "onecli login failed: could not reach OneCLI");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_given_up_is_kept_to_end_until_onecli_confirms_it_over() {
        let held = Connection::new(None, vec!["old".into()]);
        // One just started is saved as one to end until a machine's record holds it.
        held.starting("s1");
        held.starting("s2");
        assert_eq!(held.unrecorded(), ["s1", "s2"]);
        held.recorded("s1");
        held.end_later("s2");
        held.end_later("s2");
        assert_eq!(held.unrecorded(), Vec::<String>::new());
        assert_eq!(held.ending(), ["old", "s2"]);
        held.ended("old");
        assert_eq!(held.ending(), ["s2"]);
        // Machines catch up with every change of the link.
        let before = held.changes();
        held.set_link(None);
        assert_ne!(held.changes(), before);
    }

    #[test]
    fn the_gateway_address_becomes_claudes_base_url() {
        assert_eq!(anthropic_base_url("https://gateway.onecli.sh:443").unwrap(), "https://gateway.onecli.sh/r/api.anthropic.com");
        assert_eq!(anthropic_base_url("https://gateway.onecli.sh").unwrap(), "https://gateway.onecli.sh/r/api.anthropic.com");
        assert_eq!(anthropic_base_url("https://gw.acme.com:8443/").unwrap(), "https://gw.acme.com:8443/r/api.anthropic.com");
        assert_eq!(anthropic_base_url("http://10.0.0.5:10255").unwrap(), "http://10.0.0.5:10255/r/api.anthropic.com");
        // Nothing but a host may follow the scheme: the value is written into a file a shell reads.
        for bad in ["gateway.onecli.sh", "https://", "https://gw.acme.com/x", "https://gw.acme.com;id", "https://a b", "ftp://gw"] {
            assert!(anthropic_base_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_gateway_address_becomes_codexs_base_url() {
        assert_eq!(super::openai_base_url("https://gateway.onecli.sh:443").unwrap(), "https://gateway.onecli.sh/r/api.openai.com/v1");
        assert!(super::openai_base_url("https://gw.acme.com;id").is_err());
    }
}
