use rusqlite::Result;
use std::collections::HashMap;

use super::db::{Database, IncomingOperation};
use super::models::{Contact, DmOperation, LocalProfile, Message};

/// Async access to the same SQLite connection used by startup and synchronous tests.
pub(crate) struct BackgroundDatabase<'a>(&'a Database);

impl Database {
    pub(crate) fn background(&self) -> BackgroundDatabase<'_> {
        BackgroundDatabase(self)
    }
}

// Each query owns its inputs before dispatching to the blocking pool.
macro_rules! queries {
    ($( $method:ident($( $arg:ident: $ty:ty => $owned:expr => $passed:expr ),*) -> $ret:ty; )*) => {
        impl BackgroundDatabase<'_> {
            $(
                pub(crate) async fn $method(&self, $($arg: $ty),*) -> Result<$ret> {
                    $(let $arg = $owned;)*
                    self.0.run(move |db| db.$method($($passed),*)).await
                }
            )*
        }
    };
}

queries! {
    get_local_profile() -> Option<LocalProfile>;
    update_profile(nickname: &str => nickname.to_owned() => &nickname, avatar: Option<&str> => avatar.map(str::to_owned) => avatar.as_deref()) -> ();
    get_contacts() -> Vec<Contact>;
    get_contact(peer: &str => peer.to_owned() => &peer) -> Option<Contact>;
    delete_contact(peer: &str => peer.to_owned() => &peer) -> ();
    handle_profile_handshake(peer: &str => peer.to_owned() => &peer, name: &str => name.to_owned() => &name, avatar: Option<&str> => avatar.map(str::to_owned) => avatar.as_deref()) -> Contact;
    accept_dm_contact(peer: &str => peer.to_owned() => &peer) -> bool;
    dm_contact_accepted(peer: &str => peer.to_owned() => &peer) -> bool;
    record_dm_contact_request(peer: &str => peer.to_owned() => &peer) -> bool;
    get_dm_contact_requests() -> Vec<String>;
    dismiss_dm_contact_request(peer: &str => peer.to_owned() => &peer) -> ();
    insert_message(message: &Message => message.clone() => &message) -> ();
    insert_message_if_absent(message: &Message => message.clone() => &message) -> bool;
    receive_dm_message(message: &Message => message.clone() => &message) -> Option<bool>;
    queue_dm_operation(id: &str => id.to_owned() => &id, peer: &str => peer.to_owned() => &peer, author: &str => author.to_owned() => &author, op: &DmOperation => op.clone() => &op) -> bool;
    receive_dm_operation(peer: &str => peer.to_owned() => &peer, id: &str => id.to_owned() => &id, op: &DmOperation => op.clone() => &op) -> IncomingOperation;
    outbox_peers(author: &str => author.to_owned() => &author, now: i64 => now => now) -> Vec<String>;
    next_dm_operation(peer: &str => peer.to_owned() => &peer, author: &str => author.to_owned() => &author) -> Option<(String, String)>;
    finish_dm_operation(id: &str => id.to_owned() => &id) -> ();
    get_message(id: &str => id.to_owned() => &id) -> Option<Message>;
    edit_message(id: &str => id.to_owned() => &id, text: &str => text.to_owned() => &text) -> ();
    edit_authored_message(id: &str => id.to_owned() => &id, chat: &str => chat.to_owned() => &chat, author: &str => author.to_owned() => &author, text: &str => text.to_owned() => &text) -> bool;
    delete_authored_message(id: &str => id.to_owned() => &id, chat: &str => chat.to_owned() => &chat, author: &str => author.to_owned() => &author) -> bool;
    delete_message(id: &str => id.to_owned() => &id) -> ();
    mark_message_delivered(id: &str => id.to_owned() => &id) -> ();
    mark_outgoing_dm_delivered(id: &str => id.to_owned() => &id, peer: &str => peer.to_owned() => &peer, author: &str => author.to_owned() => &author) -> bool;
    next_undelivered_dm(peer: &str => peer.to_owned() => &peer, author: &str => author.to_owned() => &author) -> Option<Message>;
    get_undelivered_messages(peer: &str => peer.to_owned() => &peer) -> Vec<Message>;
    get_all_settings() -> HashMap<String, String>;
    set_setting(key: &str => key.to_owned() => &key, value: &str => value.to_owned() => &value) -> ();
}
