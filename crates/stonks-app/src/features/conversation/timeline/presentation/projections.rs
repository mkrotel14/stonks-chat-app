//! Plain data shared by the measured rows and the viewport. Theme, permissions
//! for actions, and image/player ownership are still evaluated by the caller.

use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
};

use gpui_kit::{ElementId, EntityId, Window};
use stonks_core::{
    connection::{AppSnapshot, ClientChannel, ClientMember, ClientRole, ClientUser},
    messages::models::TimelineMessage,
};
use stonks_ui::markdown::MentionContext;

use super::{author, media::PlayableKeys};

#[derive(Default)]
pub(super) struct Cache {
    scope: Option<(u64, Option<String>)>,
    metadata: Option<(MetadataInputs, Rc<Metadata>)>,
    pub(super) playable: PlayableKeys,
}

pub(super) struct Metadata {
    pub(super) author_headers: HashMap<String, author::Header>,
    users: Vec<(String, String)>,
    channels: Vec<(String, String)>,
    roles: Vec<(String, String, Option<String>)>,
}

impl Metadata {
    pub(super) fn mentions(&self) -> MentionContext<'_> {
        MentionContext {
            users: &self.users,
            channels: &self.channels,
            roles: &self.roles,
        }
    }
}

impl Cache {
    pub(super) fn with_window<R>(
        window: &mut Window,
        view: EntityId,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let key = ElementId::NamedInteger("timeline-projections".into(), view.as_u64());
        window.with_global_id(key, |id, window| {
            window.with_element_state(id, |cache: Option<Self>, _| {
                let mut cache = cache.unwrap_or_default();
                (f(&mut cache), cache)
            })
        })
    }

    pub(super) fn set_scope(&mut self, generation: u64, channel: Option<&str>) {
        if !self
            .scope
            .as_ref()
            .is_some_and(|(previous, id)| *previous == generation && id.as_deref() == channel)
        {
            *self = Self {
                scope: Some((generation, channel.map(str::to_owned))),
                ..Self::default()
            };
        }
    }

    pub(super) fn clear_metadata(&mut self) {
        self.metadata = None;
    }
}

// Compare only the fields read by header and mention resolution. In particular,
// presence, read receipts, and reactions don't require rebuilding these tables.
type Label = (String, String);
type UserFields = (String, String, Option<String>, Option<serde_json::Value>);
type MemberFields = (String, Option<String>, Vec<String>);
type RoleFields<S> = (S, S, Option<S>, Option<i64>, Option<(S, S)>);

struct MetadataInputs {
    has_snapshot: bool,
    autumn: Option<String>,
    authors: Vec<Label>,
    users: Vec<UserFields>,
    channels: Vec<Label>,
    members: Vec<MemberFields>,
    roles: Vec<RoleFields<String>>,
}

fn user_fields(user: &ClientUser) -> (&str, &str, Option<&str>, Option<&serde_json::Value>) {
    (
        &user.id,
        user.display_name.as_deref().unwrap_or(&user.username),
        user.pronouns.as_deref(),
        user.bot.as_ref(),
    )
}

fn channel_fields(channel: &ClientChannel) -> (&str, &str) {
    (
        &channel.id,
        channel
            .name
            .as_deref()
            .unwrap_or(if channel.channel_type == "SavedMessages" {
                "saved-notes"
            } else {
                "conversation"
            }),
    )
}

fn member_fields(member: &ClientMember) -> (&str, Option<&str>, &[String]) {
    (&member.id.user, member.pronouns.as_deref(), &member.roles)
}

fn role_fields<'a>((id, role): (&'a String, &'a ClientRole)) -> RoleFields<&'a str> {
    (
        id,
        &role.name,
        role.colour.as_deref(),
        role.rank,
        role.icon
            .as_ref()
            .map(|icon| (icon.tag.as_str(), icon.id.as_str())),
    )
}

impl Cache {
    pub(super) fn metadata(
        &mut self,
        channel: Option<&str>,
        snapshot: Option<&AppSnapshot>,
        autumn: Option<&str>,
        messages: &[TimelineMessage],
    ) -> Rc<Metadata> {
        let server_id = snapshot
            .and_then(|snapshot| {
                snapshot
                    .channels
                    .iter()
                    .find(|entry| Some(entry.id.as_str()) == channel)
            })
            .and_then(|entry| entry.server.as_deref());
        let server = snapshot
            .zip(server_id)
            .and_then(|(snapshot, id)| snapshot.servers.iter().find(|server| server.id == id));
        let authors = messages
            .iter()
            .map(|message| (message.author_id.as_str(), message.author_name.as_str()));
        let users = snapshot.into_iter().flat_map(|snapshot| {
            snapshot
                .users
                .iter()
                .chain(std::iter::once(&snapshot.current_user))
                .map(user_fields)
        });
        let channels = snapshot
            .into_iter()
            .flat_map(|snapshot| snapshot.channels.iter().map(channel_fields));
        let members = snapshot.into_iter().flat_map(|snapshot| {
            snapshot
                .members
                .iter()
                .filter(move |member| Some(member.id.server.as_str()) == server_id)
                .map(member_fields)
        });
        let roles = server
            .into_iter()
            .flat_map(|server| server.roles.iter().map(role_fields));
        if let Some((inputs, metadata)) = &self.metadata {
            if inputs.has_snapshot == snapshot.is_some()
                && inputs.autumn.as_deref() == autumn
                && authors.clone().eq(inputs
                    .authors
                    .iter()
                    .map(|(id, name)| (id.as_str(), name.as_str())))
                && users
                    .clone()
                    .eq(inputs.users.iter().map(|(id, name, pronouns, bot)| {
                        (
                            id.as_str(),
                            name.as_str(),
                            pronouns.as_deref(),
                            bot.as_ref(),
                        )
                    }))
                && channels.clone().eq(inputs
                    .channels
                    .iter()
                    .map(|(id, name)| (id.as_str(), name.as_str())))
                && members
                    .clone()
                    .eq(inputs.members.iter().map(|(id, pronouns, roles)| {
                        (id.as_str(), pronouns.as_deref(), roles.as_slice())
                    }))
                && roles
                    .clone()
                    .eq(inputs.roles.iter().map(|(id, name, colour, rank, icon)| {
                        (
                            id.as_str(),
                            name.as_str(),
                            colour.as_deref(),
                            *rank,
                            icon.as_ref().map(|(tag, id)| (tag.as_str(), id.as_str())),
                        )
                    }))
            {
                return metadata.clone();
            }
        }
        let inputs = MetadataInputs {
            has_snapshot: snapshot.is_some(),
            autumn: autumn.map(str::to_owned),
            authors: authors
                .clone()
                .map(|(id, name)| (id.to_owned(), name.to_owned()))
                .collect(),
            users: users
                .clone()
                .map(|(id, name, pronouns, bot)| {
                    (
                        id.to_owned(),
                        name.to_owned(),
                        pronouns.map(str::to_owned),
                        bot.cloned(),
                    )
                })
                .collect(),
            channels: channels
                .map(|(id, name)| (id.to_owned(), name.to_owned()))
                .collect(),
            members: members
                .map(|(id, pronouns, roles)| {
                    (id.to_owned(), pronouns.map(str::to_owned), roles.to_vec())
                })
                .collect(),
            roles: roles
                .map(|(id, name, colour, rank, icon)| {
                    (
                        id.to_owned(),
                        name.to_owned(),
                        colour.map(str::to_owned),
                        rank,
                        icon.map(|(tag, id)| (tag.to_owned(), id.to_owned())),
                    )
                })
                .collect(),
        };
        let author_headers = snapshot
            .map(|snapshot| {
                authors
                    .clone()
                    .map(|(id, _)| id)
                    .collect::<HashSet<_>>()
                    .into_iter()
                    .map(|id| {
                        (
                            id.to_owned(),
                            author::header(snapshot, channel.unwrap_or_default(), id, autumn),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        // Preserve snapshot labels and the first history fallback for each author.
        let mut known: HashSet<_> = users.clone().map(|(id, ..)| id).collect();
        let mut mention_users: Vec<_> = users
            .map(|(id, name, ..)| (id.to_owned(), name.to_owned()))
            .collect();
        mention_users.extend(
            authors.filter_map(|(id, name)| {
                known.insert(id).then(|| (id.to_owned(), name.to_owned()))
            }),
        );
        let metadata = Rc::new(Metadata {
            author_headers,
            users: mention_users,
            channels: inputs.channels.clone(),
            roles: inputs
                .roles
                .iter()
                .map(|(id, name, colour, ..)| (id.clone(), name.clone(), colour.clone()))
                .collect(),
        });
        self.metadata = Some((inputs, metadata.clone()));
        metadata
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use stonks_core::messages::normalize::normalize_message;

    fn snapshot() -> AppSnapshot {
        AppSnapshot {
            current_user: serde_json::from_value(json!({"_id":"me", "username":"Me"})).unwrap(),
            users: serde_json::from_value(json!([
                {"_id":"known", "username":"Snapshot name", "pronouns":"global"}
            ]))
            .unwrap(),
            channels: serde_json::from_value(json!([
                {"_id":"channel", "channel_type":"TextChannel", "server":"server", "name":"chat"}
            ]))
            .unwrap(),
            servers: serde_json::from_value(json!([
                {"_id":"server", "name":"Server", "owner":"me", "roles": {
                    "role": {"name":"Role", "rank":1, "icon":{"_id":"icon", "tag":"icons"}}
                }}
            ]))
            .unwrap(),
            members: serde_json::from_value(json!([
                {"_id":{"server":"server", "user":"known"}, "roles":["role"], "pronouns":"member"}
            ]))
            .unwrap(),
            unreads: Vec::new(),
            voice_states: Vec::new(),
        }
    }

    fn message(id: &str, author: &str, name: &str) -> TimelineMessage {
        let mut message = normalize_message(
            &json!({"_id":id, "channel":"channel", "author":author}),
            &HashMap::new(),
            &HashMap::new(),
            None,
        )
        .unwrap();
        message.author_name = name.to_owned();
        message
    }

    #[test]
    fn window_redraws_reuse_the_projection_state() {
        use gpui_kit::{
            div, AnyWindowHandle, AppContext, Context, IntoElement, Render, WindowOptions,
        };

        #[derive(Default)]
        struct Probe(Vec<Rc<Metadata>>);

        impl Render for Probe {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let metadata = Cache::with_window(window, cx.entity_id(), |cache| {
                    cache.set_scope(1, Some("channel"));
                    cache.metadata(Some("channel"), None, None, &[])
                });
                self.0.push(metadata);
                div()
            }
        }

        gpui_kit::platform::headless().run(|cx| {
            let open = cx.open_window(WindowOptions::default(), |_, cx| {
                cx.new(|_| Probe::default())
            });
            cx.spawn(async move |cx| {
                let opened = open.await;
                cx.update(|cx| cx.quit());
                let handle = opened.unwrap();
                for _ in 0..2 {
                    AnyWindowHandle::from(handle)
                        .update(cx, |_, window, cx| {
                            window.refresh();
                            window.draw(cx).clear(cx);
                        })
                        .unwrap();
                }
                handle
                    .update(cx, |probe, _, _| {
                        assert!(probe.0.len() >= 2);
                        assert!(probe
                            .0
                            .iter()
                            .all(|metadata| Rc::ptr_eq(&probe.0[0], metadata)));
                    })
                    .unwrap();
            })
            .detach();
        });
    }

    #[test]
    fn unchanged_redraws_reuse_metadata_and_unrelated_changes_do_not_rebuild_it() {
        let mut cache = Cache::default();
        let mut session = snapshot();
        let mut history = vec![
            message("1", "known", "History name"),
            message("2", "missing", "First fallback"),
            message("3", "missing", "Second fallback"),
        ];
        let render = |cache: &mut Cache, session: &AppSnapshot, history: &[TimelineMessage]| {
            cache.metadata(
                Some("channel"),
                Some(session),
                Some("https://cdn.example.test"),
                history,
            )
        };
        let first = render(&mut cache, &session, &history);
        assert_eq!(
            first.mentions().users,
            [
                ("known".into(), "Snapshot name".into()),
                ("me".into(), "Me".into()),
                ("missing".into(), "First fallback".into()),
            ]
        );
        assert_eq!(
            first.author_headers["known"].pronouns.as_deref(),
            Some("member")
        );
        assert!(Rc::ptr_eq(&first, &render(&mut cache, &session, &history)));

        session.users[0].online = true;
        session.channels[0].last_message_id = Some("3".into());
        history[1].content = Some("unrelated edit".into());
        assert!(Rc::ptr_eq(&first, &render(&mut cache, &session, &history)));

        // Replacement in place can change the fallback without changing the length.
        history[1] = message("4", "other", "New author");
        let changed = render(&mut cache, &session, &history);
        assert!(!Rc::ptr_eq(&first, &changed));
        assert!(changed
            .mentions()
            .users
            .contains(&("missing".into(), "Second fallback".into())));
        history.remove(2);
        let changed = render(&mut cache, &session, &history);
        assert!(!changed.author_headers.contains_key("missing"));
    }

    #[test]
    fn metadata_tracks_in_place_session_changes_and_scope_resets() {
        let mut cache = Cache::default();
        cache.set_scope(1, Some("channel"));
        let mut session = snapshot();
        let history = [message("1", "known", "History name")];
        let render = |cache: &mut Cache, session: Option<&AppSnapshot>, autumn: Option<&str>| {
            cache.metadata(Some("channel"), session, autumn, &history)
        };
        let first = render(&mut cache, Some(&session), Some("https://old.example.test"));
        assert_eq!(
            first.author_headers["known"].role_icon_url.as_deref(),
            Some("https://old.example.test/icons/icon")
        );

        session.users[0].display_name = Some("New name".into());
        session.users[0].bot = Some(json!({"owner": "me"}));
        session.members[0].pronouns = None;
        session.channels[0].name = Some("new-chat".into());
        session.servers[0].roles.get_mut("role").unwrap().colour = Some("#123456".into());
        let changed = render(&mut cache, Some(&session), Some("https://old.example.test"));
        assert_eq!(changed.mentions().users[0].1, "New name");
        assert_eq!(changed.mentions().channels[0].1, "new-chat");
        assert_eq!(changed.mentions().roles[0].2.as_deref(), Some("#123456"));
        assert_eq!(
            changed.author_headers["known"].pronouns.as_deref(),
            Some("global")
        );
        assert!(changed.author_headers["known"].bot);

        let moved_cdn = render(&mut cache, Some(&session), Some("https://new.example.test"));
        assert_eq!(
            moved_cdn.author_headers["known"].role_icon_url.as_deref(),
            Some("https://new.example.test/icons/icon")
        );
        cache.set_scope(1, Some("channel"));
        assert!(Rc::ptr_eq(
            &moved_cdn,
            &render(&mut cache, Some(&session), Some("https://new.example.test"))
        ));
        cache.set_scope(2, Some("channel"));
        assert!(!Rc::ptr_eq(
            &moved_cdn,
            &render(&mut cache, Some(&session), Some("https://new.example.test"))
        ));
        cache.set_scope(2, Some("other"));
        let unscoped = cache.metadata(Some("other"), Some(&session), None, &history);
        assert!(unscoped.mentions().roles.is_empty());
        assert!(unscoped.author_headers["known"].role_icon_url.is_none());
        let offline = cache.metadata(None, None, None, &[]);
        assert!(offline.author_headers.is_empty());
        assert!(offline.mentions().users.is_empty());
    }
}
