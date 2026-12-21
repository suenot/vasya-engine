//! Guards the patched `grammers-session` in `vendor/`: Telegram pushes plain
//! private messages in the compact `updateShortMessage` form, which carries only
//! the other user's id. Upstream 0.8 expanded it into a message of a basic
//! group with that id, so the message was filed under a chat that does not
//! exist and never showed up in the private one.

use grammers_session::updates::{MessageBoxes, UpdatesLike};
use grammers_tl_types as tl;

const USER: i64 = 7_000_000_001;

fn short_message(out: bool) -> tl::enums::Updates {
    tl::types::UpdateShortMessage {
        out,
        mentioned: false,
        media_unread: false,
        silent: false,
        id: 17,
        user_id: USER,
        message: "plain text".into(),
        pts: 101,
        pts_count: 1,
        date: 1_700_000_000,
        fwd_from: None,
        via_bot_id: None,
        reply_to: None,
        entities: None,
        ttl_period: None,
    }
    .into()
}

fn peer_after(out: bool) -> tl::enums::Peer {
    let mut boxes = MessageBoxes::new();
    boxes.set_state(
        tl::types::updates::State {
            pts: 100,
            qts: 0,
            date: 1_700_000_000,
            seq: 1,
            unread_count: 0,
        }
        .into(),
    );
    let Ok((updates, _, _)) = boxes.process_updates(UpdatesLike::Updates(short_message(out)))
    else {
        panic!("the update follows the state, there is no gap");
    };
    let [(tl::enums::Update::NewMessage(update), _)] = updates.as_slice() else {
        panic!("one new message expected, got {} updates", updates.len());
    };
    let tl::enums::Message::Message(message) = &update.message else {
        panic!("a full message expected");
    };
    assert_eq!(message.id, 17);
    assert_eq!(message.message, "plain text");
    assert_eq!(message.out, out);
    message.peer_id.clone()
}

#[test]
fn incoming_short_message_belongs_to_the_private_chat() {
    assert_eq!(
        peer_after(false),
        tl::types::PeerUser { user_id: USER }.into()
    );
}

#[test]
fn own_short_message_from_another_device_belongs_to_the_private_chat() {
    assert_eq!(
        peer_after(true),
        tl::types::PeerUser { user_id: USER }.into()
    );
}
