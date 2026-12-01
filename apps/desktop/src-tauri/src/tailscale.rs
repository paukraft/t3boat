//! This computer's Tailscale Serve address for a machine's proxy: T3 Code on another device pairs
//! with it to reach the machine through t3boat, which wakes it, as for this computer's T3 Code.

use crate::process::command;
use anyhow::{anyhow, bail, Result};
use serde_json::Value;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

/// The HTTPS URL Tailscale Serve forwards to the proxy on `port`, or how to set it up.
pub async fn serve_url(port: u16) -> Result<String> {
    let bin = locate().ok_or_else(|| anyhow!("Tailscale is not installed on this computer"))?;
    let out = command(bin).args(["serve", "status", "--json"]).stdin(Stdio::null()).kill_on_drop(true).output();
    let out = tokio::time::timeout(Duration::from_secs(10), out)
        .await
        .map_err(|_| anyhow!("Tailscale did not answer"))??;
    if !out.status.success() {
        bail!("tailscale serve status: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let status: Value = serde_json::from_slice(&out.stdout)?;
    find_url(&status, port).ok_or_else(|| {
        anyhow!("Tailscale Serve doesn't forward to this machine yet. Run: tailscale serve --bg --https={port} http://127.0.0.1:{port}")
    })
}

/// On PATH, else where the macOS app and Homebrew put it: apps started from the Finder have a
/// short PATH.
fn locate() -> Option<PathBuf> {
    which::which("tailscale").ok().or_else(|| {
        ["/Applications/Tailscale.app/Contents/MacOS/Tailscale", "/opt/homebrew/bin/tailscale", "/usr/local/bin/tailscale"]
            .into_iter()
            .map(PathBuf::from)
            .find(|p| p.is_file())
    })
}

/// `serve status --json`: `Web` maps `host:port` to its handlers, `TCP` says which ports are HTTPS.
fn find_url(status: &Value, port: u16) -> Option<String> {
    let targets = [format!("http://127.0.0.1:{port}"), format!("http://localhost:{port}")];
    status["Web"].as_object()?.iter().find_map(|(host_port, web)| {
        let proxy = web["Handlers"]["/"]["Proxy"].as_str()?.trim_end_matches('/');
        let (_, listen) = host_port.rsplit_once(':')?;
        let https = status["TCP"][listen]["HTTPS"] == true;
        (https && targets.iter().any(|t| t == proxy)).then(|| format!("https://{}", host_port.trim_end_matches(":443")))
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn finds_the_https_address_forwarding_to_the_proxy() {
        let status = json!({
            "TCP": { "443": { "HTTPS": true }, "47731": { "HTTPS": true }, "8080": { "HTTP": true } },
            "Web": {
                "mini.tail1.ts.net:443": { "Handlers": { "/": { "Proxy": "http://127.0.0.1:3000" } } },
                "mini.tail1.ts.net:47731": { "Handlers": { "/": { "Proxy": "http://127.0.0.1:47731" } } },
                "mini.tail1.ts.net:8080": { "Handlers": { "/": { "Proxy": "http://127.0.0.1:47732" } } },
            },
        });
        assert_eq!(super::find_url(&status, 47731).as_deref(), Some("https://mini.tail1.ts.net:47731"));
        assert_eq!(super::find_url(&status, 3000).as_deref(), Some("https://mini.tail1.ts.net"));
        assert_eq!(super::find_url(&status, 47732), None, "plain HTTP");
        assert_eq!(super::find_url(&json!({}), 47731), None);
    }
}
