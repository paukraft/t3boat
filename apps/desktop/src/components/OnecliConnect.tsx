import { useState } from "react";
import { call, errorText } from "../api";
import { connectOnecli } from "../onecli";
import type { UiState } from "../types";
import { Icon } from "./Icons";
import { Dots } from "./common";

interface Props {
  state: UiState;
  /** the large button of the empty main screen */
  large?: boolean;
  /** Settings has the rest: the install line, the vault to choose, Disconnect */
  onSettings: () => void;
  onError: (text: string) => void;
}

/** OneCLI on the main screen: one button that connects a vault, then a small line that says which. */
export function OnecliConnect({ state, large, onSettings, onError }: Props) {
  const [busy, setBusy] = useState(false);
  const signIn = state.onecliSignIn;

  if (state.onecli) {
    const total = state.machines.length;
    const on = state.machines.filter((m) => m.onecli && m.onecli.state !== "ended").length;
    const ended = state.machines.filter((m) => m.onecli?.state === "ended").length;
    return (
      <button className={`onecli-status${ended ? " is-warn" : ""}`} onClick={onSettings} title="OneCLI vault, in Settings">
        <Icon name="check" size={10} />
        <span className="onecli-status-text">
          OneCLI · {state.onecli.vaultName}
          {ended ? ` · ${ended} need${ended === 1 ? "s" : ""} a new session` : total ? ` · ${on}/${total} machines` : ""}
        </span>
      </button>
    );
  }

  const connect = () => {
    setBusy(true);
    connectOnecli()
      .then(
        (ended) => (ended === "pick" || ended === "install") && onSettings(),
        (e) => onError(errorText(e)),
      )
      .finally(() => setBusy(false));
  };

  return (
    <div className="onecli-connect">
      <button
        className={`btn btn-outline ${large ? "btn-lg" : "btn-sm"}`}
        disabled={busy || !!signIn}
        aria-busy={busy || !!signIn}
        onClick={connect}
      >
        {signIn ? (
          <>
            <Dots /> Approve in browser…
          </>
        ) : busy ? (
          <>
            <Dots /> Connecting…
          </>
        ) : (
          "Connect OneCLI vault"
        )}
      </button>
      {signIn ? (
        <div className="row-note">
          <span className="row-note-text">
            {signIn.code ? (
              <>
                Check that the page shows <code className="step-code">{signIn.code}</code>
              </>
            ) : (
              "Waiting for you in the browser"
            )}
          </span>
          <button className="btn btn-link" onClick={() => call("cancel_onecli_sign_in", undefined).catch((e) => onError(errorText(e)))}>
            Cancel
          </button>
        </div>
      ) : null}
    </div>
  );
}
