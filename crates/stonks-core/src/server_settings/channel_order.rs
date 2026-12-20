//! Change one channel's placement using Stoat's full category replacement API.
use super::{error, invalid, request_in_context, valid_id};
use crate::{
    channel_actions::MANAGE_CHANNEL,
    connection::{ClientCategory, ClientServer, ConnectionManager},
    error::{CommandError, ErrorCode},
    http::{AuthenticatedContext, HttpPolicy},
};
use reqwest::Method;
use serde_json::json;

#[derive(Clone, Debug)]
pub enum ChannelDropTarget {
    Uncategorized,
    CategoryEnd(String),
    Relative {
        category: String,
        anchor: String,
        after: bool,
    },
}

#[derive(Clone, Debug)]
pub struct ChannelMove {
    pub channel: String,
    pub from_category: Option<String>,
    pub target: ChannelDropTarget,
}

fn stale_layout() -> CommandError {
    error(
        ErrorCode::InvalidInput,
        "The channel layout changed. Try dragging the channel again.",
    )
}

fn updated_categories(
    server: &ClientServer,
    movement: &ChannelMove,
) -> Result<Option<Vec<ClientCategory>>, CommandError> {
    if !server.channels.contains(&movement.channel) {
        return Err(stale_layout());
    }
    let source = server
        .categories
        .iter()
        .enumerate()
        .find_map(|(group, category)| {
            let row = category
                .channels
                .iter()
                .position(|id| id == &movement.channel)?;
            Some((group, row))
        });
    if source.map(|(group, _)| server.categories[group].id.as_str())
        != movement.from_category.as_deref()
    {
        return Err(stale_layout());
    }
    let (destination, anchor) = match &movement.target {
        ChannelDropTarget::Uncategorized => (None, None),
        ChannelDropTarget::CategoryEnd(id) => (Some(id), None),
        ChannelDropTarget::Relative {
            category,
            anchor,
            after,
        } => {
            if anchor == &movement.channel {
                return Ok(None);
            }
            (Some(category), Some((anchor, *after)))
        }
    };
    if source.is_none() && destination.is_none() {
        return Ok(None);
    }

    let mut categories = server.categories.clone();
    if let Some((group, row)) = source {
        categories[group].channels.remove(row);
    }
    if let Some(destination) = destination {
        let group = categories
            .iter()
            .position(|category| &category.id == destination)
            .ok_or_else(stale_layout)?;
        let rows = &mut categories[group].channels;
        let row = match anchor {
            Some((anchor, after)) => {
                rows.iter()
                    .position(|id| id == anchor)
                    .ok_or_else(stale_layout)?
                    + usize::from(after)
            }
            None => rows.len(),
        };
        if source == Some((group, row)) {
            return Ok(None);
        }
        rows.insert(row, movement.channel.clone());
    }
    Ok(Some(categories))
}

/// Read the complete layout, then PATCH only categories. The server publishes
/// the confirmed order through its normal ServerUpdate gateway event.
pub async fn move_channel(
    policy: &HttpPolicy,
    account: &AuthenticatedContext,
    manager: &ConnectionManager,
    server_id: &str,
    movement: &ChannelMove,
) -> Result<(), CommandError> {
    edit_categories(
        policy,
        account,
        manager,
        server_id,
        &movement.channel,
        |server| updated_categories(server, movement),
    )
    .await
}

/// Remove the category record without modifying the server's channel list.
pub async fn delete_category(
    policy: &HttpPolicy,
    account: &AuthenticatedContext,
    manager: &ConnectionManager,
    server_id: &str,
    category_id: &str,
) -> Result<(), CommandError> {
    edit_categories(policy, account, manager, server_id, category_id, |server| {
        Ok(without_category(server, category_id))
    })
    .await
}

fn without_category(server: &ClientServer, category_id: &str) -> Option<Vec<ClientCategory>> {
    let mut categories = server.categories.clone();
    categories.retain(|category| category.id != category_id);
    (categories.len() != server.categories.len()).then_some(categories)
}

async fn edit_categories(
    policy: &HttpPolicy,
    account: &AuthenticatedContext,
    manager: &ConnectionManager,
    server_id: &str,
    entry_id: &str,
    edit: impl FnOnce(&ClientServer) -> Result<Option<Vec<ClientCategory>>, CommandError>,
) -> Result<(), CommandError> {
    if !valid_id(server_id) || !valid_id(entry_id) {
        return Err(error(
            ErrorCode::InvalidInput,
            "The settings target is invalid.",
        ));
    }
    let authorize = || {
        if !policy.is_authenticated_context_current(account) {
            return Err(error(
                ErrorCode::AuthenticationFailed,
                "Log in again to edit the channel layout.",
            ));
        }
        manager
            .require_server_permission(server_id, MANAGE_CHANNEL)
            .map_err(|_| {
                error(
                    ErrorCode::AuthenticationFailed,
                    "Your account does not have permission to edit the channel layout in this server.",
                )
            })
    };
    authorize()?;
    let endpoint = ["servers", server_id];
    let value = request_in_context(policy, account, Method::GET, &endpoint, None)
        .await?
        .ok_or_else(invalid)?;
    let server: ClientServer = serde_json::from_value(value).map_err(|_| invalid())?;
    if server.id != server_id {
        return Err(invalid());
    }
    let Some(categories) = edit(&server)? else {
        return Ok(());
    };
    authorize()?;
    request_in_context(
        policy,
        account,
        Method::PATCH,
        &endpoint,
        Some(json!({"categories": categories})),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn deleting_categories_does_not_remove_channels_or_change_other_categories() {
        let mut server: ClientServer = serde_json::from_value(layout()).unwrap();
        let channels = server.channels.clone();
        let remaining = serde_json::to_value(&server.categories[1..]).unwrap();
        server.categories = without_category(&server, "one").unwrap();
        assert_eq!(serde_json::to_value(&server.categories).unwrap(), remaining);
        assert_eq!(server.channels, channels);
        assert!(without_category(&server, "one").is_none());
        server.categories = without_category(&server, "empty").unwrap();
        assert!(without_category(&server, "secret").unwrap().is_empty());
    }

    fn layout() -> serde_json::Value {
        json!({
            "_id": "server", "name": "Test", "owner": "owner",
            "channels": ["text", "voice", "middle", "hidden", "private", "loose"],
            "categories": [
                {"id":"one","title":"First","channels":["text","hidden","voice","middle"]},
                {"id":"empty","title":"Empty","channels":[]},
                {"id":"secret","title":"Private","channels":["private"]}
            ]
        })
    }

    fn movement(channel: &str, from: Option<&str>, target: ChannelDropTarget) -> ChannelMove {
        ChannelMove {
            channel: channel.into(),
            from_category: from.map(str::to_owned),
            target,
        }
    }

    fn relative(category: &str, anchor: &str, after: bool) -> ChannelDropTarget {
        ChannelDropTarget::Relative {
            category: category.into(),
            anchor: anchor.into(),
            after,
        }
    }

    #[test]
    fn inserts_before_and_after_anchors_without_reordering_hidden_channels() {
        let server = serde_json::from_value(layout()).unwrap();
        let forward = movement("text", Some("one"), relative("one", "voice", true));
        assert_eq!(
            updated_categories(&server, &forward).unwrap().unwrap()[0].channels,
            ["hidden", "voice", "text", "middle"]
        );
        let backward = movement("middle", Some("one"), relative("one", "text", false));
        assert_eq!(
            updated_categories(&server, &backward).unwrap().unwrap()[0].channels,
            ["middle", "text", "hidden", "voice"]
        );
    }

    #[test]
    fn moves_between_categories_and_uncategorized_without_changing_server_order() {
        use ChannelDropTarget::*;
        let mut server: ClientServer = serde_json::from_value(layout()).unwrap();
        let original_channels = server.channels.clone();
        let across = movement("voice", Some("one"), CategoryEnd("empty".into()));
        server.categories = updated_categories(&server, &across).unwrap().unwrap();
        assert_eq!(server.categories[0].channels, ["text", "hidden", "middle"]);
        assert_eq!(server.categories[1].channels, ["voice"]);
        let out = movement("voice", Some("empty"), Uncategorized);
        server.categories = updated_categories(&server, &out).unwrap().unwrap();
        assert!(server.categories[1].channels.is_empty());
        let into = movement("loose", None, relative("one", "text", false));
        server.categories = updated_categories(&server, &into).unwrap().unwrap();
        assert_eq!(
            server.categories[0].channels,
            ["loose", "text", "hidden", "middle"]
        );
        assert_eq!(server.categories[2].channels, ["private"]);
        assert_eq!(server.channels, original_channels);
    }

    #[test]
    fn rejects_stale_sources_and_targets_and_skips_no_op_drops() {
        use ChannelDropTarget::*;
        let server = serde_json::from_value(layout()).unwrap();
        for no_op in [
            movement("voice", Some("one"), relative("one", "voice", true)),
            movement("voice", Some("one"), relative("one", "middle", false)),
            movement("middle", Some("one"), CategoryEnd("one".into())),
            movement("loose", None, Uncategorized),
        ] {
            assert!(updated_categories(&server, &no_op).unwrap().is_none());
        }
        for stale in [
            movement("text", None, CategoryEnd("empty".into())),
            movement("removed", None, CategoryEnd("empty".into())),
            movement("text", Some("one"), CategoryEnd("deleted".into())),
            movement("voice", Some("one"), relative("empty", "text", false)),
        ] {
            assert!(updated_categories(&server, &stale).is_err());
        }
    }

    fn authorization(permissions: u64) -> ConnectionManager {
        let manager = ConnectionManager::default();
        let generation = manager.begin(None).unwrap();
        manager.publish_ready(generation, json!({
            "currentUser": {"_id":"member"},
            "ready": {
                "servers":[{"_id":"server", "owner":"owner", "default_permissions":permissions}],
                "members":[{"_id":{"server":"server","user":"member"},"roles":[]}],
                "channels":[]
            }
        }), || Ok(())).unwrap();
        manager
    }

    #[tokio::test]
    async fn channel_order_reads_full_layout_then_patches_only_categories_with_manage_channel() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let policy =
            super::super::tests::policy(format!("http://{}/api/", listener.local_addr().unwrap()));
        let account = policy.authenticated_context().unwrap();
        let movement = movement(
            "voice",
            Some("one"),
            ChannelDropTarget::CategoryEnd("empty".into()),
        );
        let requests = tokio::spawn(async move {
            for method in ["GET", "PATCH"] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    header.push(stream.read_u8().await.unwrap());
                }
                let header = String::from_utf8(header).unwrap().to_ascii_lowercase();
                assert!(header.starts_with(&format!(
                    "{} /api/servers/server ",
                    method.to_ascii_lowercase()
                )));
                assert!(header.contains("x-session-token: test-session"));
                if method == "GET" {
                    let body = layout().to_string();
                    stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
                } else {
                    let len = header
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .unwrap()
                        .parse()
                        .unwrap();
                    let mut body = vec![0; len];
                    stream.read_exact(&mut body).await.unwrap();
                    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(
                        body,
                        json!({"categories":[
                            {"id":"one","title":"First","channels":["text","hidden","middle"]},
                            {"id":"empty","title":"Empty","channels":["voice"]},
                            {"id":"secret","title":"Private","channels":["private"]}
                        ]})
                    );
                    stream
                        .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                        .await
                        .unwrap();
                }
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            move_channel(
                &policy,
                &account,
                &authorization(MANAGE_CHANNEL),
                "server",
                &movement,
            )
            .await
            .unwrap();
            requests.await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn channel_order_rejects_manage_server_alone_and_stale_account_before_network() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let policy =
            super::super::tests::policy(format!("http://{}/api/", listener.local_addr().unwrap()));
        let account = policy.authenticated_context().unwrap();
        let movement = movement("voice", Some("one"), ChannelDropTarget::Uncategorized);
        let failure = move_channel(
            &policy,
            &account,
            &authorization(1 << 1),
            "server",
            &movement,
        )
        .await
        .unwrap_err();
        assert_eq!(failure.code(), ErrorCode::AuthenticationFailed);
        policy.logout();
        let failure = move_channel(
            &policy,
            &account,
            &authorization(MANAGE_CHANNEL),
            "server",
            &movement,
        )
        .await
        .unwrap_err();
        assert_eq!(failure.code(), ErrorCode::AuthenticationFailed);
    }
}
