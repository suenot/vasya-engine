//! Buttons a bot attaches to a message: the inline keyboard under it, or the
//! reply keyboard it puts in place of the phone's keyboard.

use grammers_tl_types as tl;
use serde::{Deserialize, Serialize};

/// One button as clients see it. The callback payload of a bot stays here in
/// the engine: a press names the button by its text or position.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageButton {
    pub text: String,
    /// `callback` (press it), `text` (reply keyboard: send its text),
    /// `url`, `web_app`, `copy` or `other`.
    pub kind: String,
    /// The link of a `url` or `web_app` button.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// Why a button cannot be pressed through the API.
#[derive(Debug, PartialEq, Eq)]
pub enum PressError {
    /// The message carries no such button.
    NotFound,
    /// Several buttons carry this text: name one by row and column.
    Ambiguous,
    /// The button is not a callback; the message says what to do instead.
    NotCallback(String),
}

fn rows(markup: &tl::enums::ReplyMarkup) -> &[tl::enums::KeyboardButtonRow] {
    match markup {
        tl::enums::ReplyMarkup::ReplyInlineMarkup(m) => &m.rows,
        tl::enums::ReplyMarkup::ReplyKeyboardMarkup(m) => &m.rows,
        _ => &[],
    }
}

fn row_buttons(row: &tl::enums::KeyboardButtonRow) -> &[tl::enums::KeyboardButton] {
    let tl::enums::KeyboardButtonRow::Row(row) = row;
    &row.buttons
}

fn describe(button: &tl::enums::KeyboardButton) -> MessageButton {
    use tl::enums::KeyboardButton as B;
    let (kind, url) = match button {
        B::Button(_) => ("text", None),
        B::Callback(_) => ("callback", None),
        B::Url(b) => ("url", Some(b.url.clone())),
        B::UrlAuth(b) => ("url", Some(b.url.clone())),
        B::WebView(b) => ("web_app", Some(b.url.clone())),
        B::SimpleWebView(b) => ("web_app", Some(b.url.clone())),
        B::Copy(_) => ("copy", None),
        _ => ("other", None),
    };
    MessageButton {
        text: button.text(),
        kind: kind.to_string(),
        url,
    }
}

/// The buttons of a message row by row, `None` when it has none.
pub fn message_buttons(markup: Option<&tl::enums::ReplyMarkup>) -> Option<Vec<Vec<MessageButton>>> {
    let list: Vec<Vec<MessageButton>> = rows(markup?)
        .iter()
        .map(|row| row_buttons(row).iter().map(describe).collect())
        .collect();
    (!list.is_empty()).then_some(list)
}

/// Which button to press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ButtonRef<'a> {
    Text(&'a str),
    /// Row and column, both from 0.
    At(usize, usize),
}

/// The callback payload of the chosen button.
pub fn callback_data(
    markup: Option<&tl::enums::ReplyMarkup>,
    target: &ButtonRef<'_>,
) -> Result<Vec<u8>, PressError> {
    let rows = markup.map(rows).unwrap_or_default();
    let button = match target {
        ButtonRef::At(row, column) => rows.get(*row).and_then(|r| row_buttons(r).get(*column)),
        ButtonRef::Text(text) => {
            let mut hits = rows
                .iter()
                .flat_map(row_buttons)
                .filter(|b| b.text().trim() == text.trim());
            let first = hits.next();
            if hits.next().is_some() {
                return Err(PressError::Ambiguous);
            }
            first
        }
    }
    .ok_or(PressError::NotFound)?;
    use tl::enums::KeyboardButton as B;
    match button {
        B::Callback(b) if b.requires_password => Err(PressError::NotCallback(
            "This button asks for the account password; press it in Telegram".into(),
        )),
        B::Callback(b) => Ok(b.data.clone()),
        B::Button(b) => Err(PressError::NotCallback(format!(
            "This is a keyboard button: send its text \"{}\" as a message",
            b.text
        ))),
        other => Err(PressError::NotCallback(format!(
            "A button of kind \"{}\" cannot be pressed through the API",
            describe(other).kind
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn callback(text: &str, data: &[u8], requires_password: bool) -> tl::enums::KeyboardButton {
        tl::types::KeyboardButtonCallback {
            requires_password,
            text: text.into(),
            data: data.to_vec(),
        }
        .into()
    }

    fn inline(rows: Vec<Vec<tl::enums::KeyboardButton>>) -> tl::enums::ReplyMarkup {
        tl::types::ReplyInlineMarkup {
            rows: rows
                .into_iter()
                .map(|buttons| tl::types::KeyboardButtonRow { buttons }.into())
                .collect(),
        }
        .into()
    }

    fn sample() -> tl::enums::ReplyMarkup {
        let url = tl::types::KeyboardButtonUrl {
            text: "Preview".into(),
            url: "https://example.com".into(),
        };
        inline(vec![
            vec![
                callback("Publish", b"ok:1", false),
                callback("Revise", b"re:1", false),
            ],
            vec![url.into(), callback("Revise", b"re:2", false)],
            vec![callback("Transfer", b"tr", true)],
        ])
    }

    #[test]
    fn lists_buttons_row_by_row_without_callback_data() {
        let list = message_buttons(Some(&sample())).unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[0][0].text, "Publish");
        assert_eq!(list[0][0].kind, "callback");
        assert_eq!(list[1][0].kind, "url");
        assert_eq!(list[1][0].url.as_deref(), Some("https://example.com"));
        let json = serde_json::to_string(&list).unwrap();
        assert!(!json.contains("ok:1"));
    }

    #[test]
    fn a_message_without_buttons_has_none() {
        assert_eq!(message_buttons(None), None);
        assert_eq!(message_buttons(Some(&inline(vec![]))), None);
        let hide = tl::types::ReplyKeyboardHide { selective: false }.into();
        assert_eq!(message_buttons(Some(&hide)), None);
    }

    #[test]
    fn finds_the_payload_by_text_and_by_position() {
        let m = sample();
        assert_eq!(
            callback_data(Some(&m), &ButtonRef::Text(" Publish ")),
            Ok(b"ok:1".to_vec())
        );
        assert_eq!(
            callback_data(Some(&m), &ButtonRef::At(1, 1)),
            Ok(b"re:2".to_vec())
        );
    }

    #[test]
    fn refuses_what_it_cannot_press() {
        let m = sample();
        assert_eq!(
            callback_data(Some(&m), &ButtonRef::Text("Revise")),
            Err(PressError::Ambiguous)
        );
        assert_eq!(
            callback_data(Some(&m), &ButtonRef::Text("Nope")),
            Err(PressError::NotFound)
        );
        assert_eq!(
            callback_data(Some(&m), &ButtonRef::At(9, 0)),
            Err(PressError::NotFound)
        );
        assert_eq!(
            callback_data(None, &ButtonRef::At(0, 0)),
            Err(PressError::NotFound)
        );
        for at in [ButtonRef::At(1, 0), ButtonRef::At(2, 0)] {
            assert!(matches!(
                callback_data(Some(&m), &at),
                Err(PressError::NotCallback(_))
            ));
        }
    }

    #[test]
    fn a_reply_keyboard_button_says_to_send_its_text() {
        let button = tl::types::KeyboardButton {
            text: "Start".into(),
        };
        let markup: tl::enums::ReplyMarkup = tl::types::ReplyKeyboardMarkup {
            resize: true,
            single_use: false,
            selective: false,
            persistent: false,
            rows: vec![tl::types::KeyboardButtonRow {
                buttons: vec![button.into()],
            }
            .into()],
            placeholder: None,
        }
        .into();
        assert_eq!(message_buttons(Some(&markup)).unwrap()[0][0].kind, "text");
        let Err(PressError::NotCallback(why)) =
            callback_data(Some(&markup), &ButtonRef::Text("Start"))
        else {
            panic!("a keyboard button must not be pressed");
        };
        assert!(why.contains("Start"));
    }
}
