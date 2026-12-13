//! Hyprland ignores xdg_toplevel.set_minimized. Park the live main window
//! on a private special workspace instead; never unmap GPUI's surface.

use std::{io, time::Duration};

use serde::Deserialize;
use tokio::{process::Command, sync::watch};

pub(super) struct Visibility(watch::Sender<Option<bool>>);

impl Visibility {
    pub(super) fn start(compositor: &str) -> Option<Self> {
        if compositor != "Wayland"
            || !std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some_and(|v| !v.is_empty())
        {
            return None;
        }
        let (send, mut requests) = watch::channel(None);
        // Process moves in order; if requests arrive during one move, only the
        // latest queued visibility matters. IPC never runs on the UI thread.
        drop(crate::runtime::spawn_core(async move {
            while requests.changed().await.is_ok() {
                let visible = *requests.borrow_and_update();
                if let Some(visible) = visible {
                    if let Err(error) = set_visible(visible).await {
                        eprintln!("Could not change Stonks tray visibility on Hyprland: {error}");
                    }
                }
            }
        }));
        Some(Self(send))
    }

    pub(super) fn set(&self, visible: bool) {
        let _ = self.0.send(Some(visible));
    }
}

#[derive(Deserialize)]
struct Workspace {
    // Hyprland 0.57 omits `id` for special workspaces.
    id: Option<i32>,
    name: String,
}

#[derive(Deserialize)]
struct Client {
    address: String,
    pid: u32,
    class: String,
    mapped: bool,
    workspace: Workspace,
}

async fn hyprctl(args: &[&str]) -> io::Result<String> {
    let output = tokio::time::timeout(
        Duration::from_secs(1),
        Command::new("hyprctl")
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "hyprctl timed out"))??;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "hyprctl {}: {stdout}",
            output.status
        )));
    }
    Ok(stdout)
}

async fn dispatch(lua: &str, legacy: &[&str]) -> io::Result<()> {
    // New releases take a Lua dispatcher; older releases take its command name
    // and arguments. Never dispatch a shell command or change compositor config.
    if matches!(hyprctl(&["dispatch", lua]).await, Ok(reply) if reply == "ok") {
        return Ok(());
    }
    match hyprctl(legacy).await?.as_str() {
        "ok" => Ok(()),
        reply => Err(io::Error::other(reply.to_owned())),
    }
}

fn main_client(clients: &[Client], pid: u32) -> Option<&Client> {
    let mut matching = clients
        .iter()
        .filter(|client| client.pid == pid && client.class == super::APP_ID && client.mapped);
    let client = matching.next()?;
    // Distinguish the main window from detached media and other Stonks instances.
    // Refuse ambiguous matches or anything that isn't a Hyprland window address.
    let address = client.address.strip_prefix("0x")?;
    (!address.is_empty()
        && address.bytes().all(|b| b.is_ascii_hexdigit())
        && matching.next().is_none())
    .then_some(client)
}

async fn set_visible(visible: bool) -> io::Result<()> {
    let pid = std::process::id();
    let parked = format!("special:stonks-chat-{pid}");
    let clients: Vec<Client> = serde_json::from_str(&hyprctl(&["-j", "clients"]).await?)?;
    let Some(client) = main_client(&clients, pid) else {
        return Ok(());
    };
    let window = format!("address:{}", client.address);
    match (visible, client.workspace.name == parked) {
        (false, false) => {
            dispatch(
                &format!("hl.dsp.window.move({{ workspace = \"{parked}\", window = \"{window}\", silent = true }})"),
                &["dispatch", "movetoworkspacesilent", &format!("{parked},{window}")],
            )
            .await
        }
        (true, true) => {
            let active: Workspace = serde_json::from_str(&hyprctl(&["-j", "activeworkspace"]).await?)?;
            let workspace = if let Some(id) = active.id.filter(|id| *id > 0) {
                id.to_string()
            } else if !active.name.contains([',', '\n', '\r']) {
                format!("name:{}", active.name)
            } else {
                return Err(io::Error::other("unsupported active workspace name"));
            };
            dispatch(
                &format!("hl.dsp.window.move({{ workspace = {}, window = \"{window}\" }})", serde_json::to_string(&workspace)?),
                &["dispatch", "movetoworkspace", &format!("{workspace},{window}")],
            )
            .await
        }
        (true, false) => {
            dispatch(
                &format!("hl.dsp.focus({{ window = \"{window}\" }})"),
                &["dispatch", "focuswindow", &window],
            )
            .await
        }
        (false, true) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(pid: u32, class: &str, address: &str) -> Client {
        Client {
            address: address.into(),
            pid,
            class: class.into(),
            mapped: true,
            workspace: Workspace {
                id: Some(1),
                name: "1".into(),
            },
        }
    }

    #[test]
    fn parked_workspace_payload_does_not_require_a_numeric_id() {
        let workspace: Workspace = serde_json::from_str(
            r#"{"address":"special:stonks-chat-1","type":"special","name":"special:stonks-chat-1"}"#,
        )
        .unwrap();
        assert_eq!(workspace.name, "special:stonks-chat-1");
        assert_eq!(workspace.id, None);
    }

    #[test]
    fn only_a_unique_mapped_main_window_of_this_process_can_move() {
        let app = super::super::APP_ID;
        let mut clients = vec![
            client(2, app, "0x123"),
            client(1, "stonks-chat-gpui", "0x456"),
            client(1, app, "0x789"),
        ];
        assert_eq!(main_client(&clients, 1).unwrap().address, "0x789");
        clients.push(client(1, app, "0xabc"));
        assert!(main_client(&clients, 1).is_none());
        clients[3].mapped = false;
        assert_eq!(main_client(&clients, 1).unwrap().address, "0x789");
        clients[2].address = "0x789,all".into();
        assert!(main_client(&clients, 1).is_none());
    }
}
