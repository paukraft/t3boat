import { useCallback, useEffect, useRef, useState } from "react";
import { call, errorText } from "../api";
import { connectOnecli } from "../onecli";
import type { McpClient, OnecliView, Settings, UiState } from "../types";
import { AgentName, AgentNames } from "./AgentLogos";
import { Icon } from "./Icons";
import { Dots, useArmed } from "./common";
import { SubHeader } from "./SubHeader";

const CLIENTS: { id: McpClient; name: string }[] = [
  { id: "claudeCode", name: "Claude Code" },
  { id: "codex", name: "Codex" },
];

interface Props {
  state: UiState;
  /** rejects once the caller showed the error */
  onSave: (s: Settings) => Promise<void>;
  /** never rejects; errors are shown by the caller */
  onAddMcp: (client: McpClient) => Promise<void>;
  onError: (text: string) => void;
  onQuit: () => void;
  onBack: () => void;
  /** the section to scroll to as Settings opens */
  at?: "onecli" | null;
}

export function SettingsView({ state, onSave, onAddMcp, onError, onQuit, onBack, at }: Props) {
  // optimistic while saving; the backend sends the new state before the save resolves
  const [saving, setSaving] = useState<Settings | null>(null);
  const s = saving ?? state.settings;

  // hidden by default so screen recordings don't leak the email
  const [showEmail, setShowEmail] = useState(false);
  const email = state.account?.identifier;
  const plan = state.account?.plan;

  const [adding, setAdding] = useState<McpClient | null>(null);
  const add = (client: McpClient) => {
    setAdding(client);
    onAddMcp(client).finally(() => setAdding(null));
  };
  const missing = CLIENTS.filter((c) => state.mcp[c.id] === null).map((c) => c.name);

  const change = (p: Partial<Settings>) => {
    const next = { ...s, ...p };
    setSaving(next);
    // either way the props now hold the latest confirmed settings
    const done = () => setSaving(null);
    onSave(next).then(done, done);
  };

  return (
    <div className="view">
      <SubHeader title="Settings" onBack={onBack} />
      <div className="view-body settings">
        <p className="hint">
          Machines sleep 3 minutes after their agents finish and wake by themselves when you use them in T3 Code.
        </p>
        <label className="setting setting-row">
          <span className="setting-name">Start at login</span>
          <input
            type="checkbox"
            role="switch"
            className="switch"
            checked={s.startAtLogin}
            disabled={saving !== null}
            onChange={(e) => change({ startAtLogin: e.target.checked })}
          />
        </label>
        <div className="setting">
          <span className="caption">mcp</span>
          <span className="setting-name">
            Let <AgentNames names={CLIENTS.map((c) => c.name)} /> control t3boat
          </span>
          <div className="mcp-buttons">
            {CLIENTS.map((c) => {
              const added = state.mcp[c.id];
              return added ? (
                <span key={c.id} className="mcp-added">
                  <Icon name="check" size={10} />
                  <span>
                    Added to <AgentName name={c.name} />
                  </span>
                </span>
              ) : (
                <button
                  key={c.id}
                  className="btn btn-sm btn-outline"
                  disabled={added === null || adding !== null}
                  aria-busy={adding === c.id}
                  onClick={() => add(c.id)}
                >
                  {adding === c.id ? (
                    <>
                      <Dots /> Adding…
                    </>
                  ) : (
                    <span>
                      Add to <AgentName name={c.name} />
                    </span>
                  )}
                </button>
              );
            })}
          </div>
          <span className="hint">
            {missing.length ? (
              <>
                <AgentNames names={missing} /> {missing.length === 1 ? "isn't" : "aren't"} installed on this computer
              </>
            ) : (
              "Their agents can then create, wake and send work to machines"
            )}
          </span>
        </div>
        <Onecli state={state} onError={onError} scrollTo={at === "onecli"} />
      </div>
      <div className="view-foot settings-foot">
        <span className="setting-value" title="Boat account">
          {email && (
            <button className="account-email" onClick={() => setShowEmail((v) => !v)}>
              {showEmail ? email : "Show email"}
            </button>
          )}
          {email && plan && " · "}
          {plan}
        </span>
        <button className="btn btn-sm btn-quiet" onClick={onQuit}>
          Quit t3boat
        </button>
      </div>
    </div>
  );
}

const ONECLI_INSTALL = "curl -fsSL https://onecli.sh/cli/install | sh";

/** OneCLI: signing its command line tool in, then the vault machines get their sessions on. */
function Onecli({ state, onError, scrollTo }: { state: UiState; onError: (text: string) => void; scrollTo?: boolean }) {
  const section = useRef<HTMLDivElement>(null);
  const scrolled = useRef(false);
  const [view, setView] = useState<OnecliView | null>(null);
  // Once OneCLI has answered: the vault list it brings changes the section's height.
  useEffect(() => {
    if (!scrollTo || !view || scrolled.current) return;
    scrolled.current = true;
    requestAnimationFrame(() => section.current?.scrollIntoView({ block: "start" }));
  }, [scrollTo, view]);
  const [busy, setBusy] = useState(false);
  const [armed, arm] = useArmed(); // two-step confirm for "Sign out" while machines are on OneCLI
  const latest = useRef(0);
  const signIn = state.onecliSignIn;
  const waiting = !!signIn;

  const refresh = useCallback(() => {
    const req = ++latest.current;
    call("get_onecli", undefined).then(
      (v) => req === latest.current && setView(v),
      (e) => req === latest.current && onError(errorText(e)),
    );
  }, [onError]);
  // as Settings opens, and once a sign-in is over
  useEffect(() => {
    if (!waiting) refresh();
  }, [waiting, refresh]);

  const run = (job: Promise<unknown>) => {
    setBusy(true);
    job
      .catch((e) => onError(errorText(e)))
      .finally(() => {
        setBusy(false);
        refresh();
      });
  };

  const account = view?.account;
  const who = account && [account.email ?? account.device, account.organization].filter(Boolean).join(" · ");
  const vaults = view?.vaults ?? [];

  // While machines are on OneCLI it ends their sessions too: a second click confirms.
  const signOut = (
    <button
      className={`btn btn-link${armed ? " is-danger" : ""}`}
      disabled={busy}
      onClick={() => (state.onecli ? arm(() => run(call("sign_out_onecli", undefined))) : run(call("sign_out_onecli", undefined)))}
    >
      {armed ? "Click again to sign out" : "Sign out"}
    </button>
  );

  return (
    <div className="setting" ref={section}>
      <span className="setting-name">OneCLI</span>
      {signIn ? (
        <div className="row-note">
          <Dots />
          <span className="row-note-text">Approve in browser…</span>
          <button className="btn btn-link" onClick={() => call("cancel_onecli_sign_in", undefined).catch((e) => onError(errorText(e)))}>
            Cancel
          </button>
        </div>
      ) : !view ? (
        state.onecli ? null : (
          <span className="caption">
            <Dots /> asking OneCLI
          </span>
        )
      ) : !view.installed ? (
        <code className="setting-value selectable">{ONECLI_INSTALL}</code>
      ) : !account ? (
        <>
          {state.onecli ? (
            <div className="mcp-buttons">
              <span className="hint is-error">You're signed out of OneCLI. Machines keep their sessions until they run out.</span>
              {signOut}
            </div>
          ) : null}
          <button
            className="btn btn-sm btn-outline"
            disabled={busy}
            aria-busy={busy}
            // connected already (the tool was signed out since): only the sign-in is missing
            onClick={() => run(state.onecli ? call("sign_in_onecli", undefined) : connectOnecli())}
          >
            {busy ? (
              <>
                <Dots /> Opening sign-in…
              </>
            ) : state.onecli ? (
              "Sign in to OneCLI"
            ) : (
              "Connect OneCLI vault"
            )}
          </button>
        </>
      ) : (
        <>
          <div className="mcp-buttons">
            {who ? <span className="setting-value">{who}</span> : null}
            {signOut}
          </div>
          {vaults.length ? (
            <div className="pick pick-checklist" role="radiogroup" aria-label="Vault">
              <div className="pick-scroll">
                {vaults.map((v) => {
                  const active = v.id === state.onecli?.vault;
                  const choose = () => !busy && !active && run(call("connect_onecli", { vault: v.id }));
                  return (
                    <div
                      key={v.id}
                      role="radio"
                      tabIndex={0}
                      aria-checked={active}
                      aria-disabled={busy}
                      className={`pick-option${active ? " is-active" : ""}`}
                      onClick={choose}
                      onKeyDown={(e) => {
                        if (e.key === " " || e.key === "Enter") {
                          e.preventDefault();
                          choose();
                        }
                      }}
                    >
                      <span className="pick-text">
                        <span className="pick-title">
                          <span className="pick-name" title={v.name}>
                            {v.name}
                          </span>
                          <button
                            className="btn btn-link vault-services"
                            title="Manage this vault's services in OneCLI"
                            onClick={(e) => {
                              e.stopPropagation();
                              call("open_onecli_vault", { vault: v.id }).catch((err) => onError(errorText(err)));
                            }}
                            onKeyDown={(e) => e.stopPropagation()}
                          >
                            {v.serviceCount} {v.serviceCount === 1 ? "service" : "services"} ↗
                          </button>
                        </span>
                      </span>
                    </div>
                  );
                })}
              </div>
            </div>
          ) : null}
        </>
      )}
      {view?.error ? <span className="hint is-error">{view.error}</span> : null}
      <span className="hint">
        {signIn?.code ? (
          <>
            Check that the page shows <code className="step-code">{signIn.code}</code>
          </>
        ) : view && !view.installed ? (
          "The machine holds a session token, never your key. Install OneCLI with the line above"
        ) : state.onecli ? (
          vaults.length > 1 ? (
            "Machines switch vault as they next run. Signing out takes every machine off OneCLI: its agents go back to their own sign-in"
          ) : (
            "Signing out takes every machine off OneCLI: its agents go back to their own sign-in"
          )
        ) : account && !vaults.length ? (
          "Your OneCLI sign-in reaches no vault"
        ) : account ? (
          "Pick a vault to connect. The machine holds a session token, never your key"
        ) : (
          "The machine holds a session token, never your key"
        )}
      </span>
    </div>
  );
}
