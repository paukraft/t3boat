import { call } from "./api";

/** How a try to connect OneCLI ended. pick: Settings shows what is left (no vault to connect). */
export type OnecliConnect = "connected" | "pick" | "install" | "cancelled";

/**
 * Connects the OneCLI vault in one go: signs the `onecli` command line tool in through the browser
 * if it is signed out, then connects its first vault. Settings switches to another in one click.
 */
export async function connectOnecli(): Promise<OnecliConnect> {
  let view = await call("get_onecli", undefined);
  if (view.connected) return "connected";
  if (!view.installed) return "install";
  if (!view.account) {
    if (view.error) throw view.error;
    if (!(await call("sign_in_onecli", undefined))) return "cancelled";
    view = await call("get_onecli", undefined);
  }
  if (!view.vaults.length) {
    if (view.error) throw view.error;
    return "pick";
  }
  await call("connect_onecli", { vault: view.vaults[0].id });
  return "connected";
}
