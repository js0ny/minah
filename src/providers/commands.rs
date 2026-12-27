use crate::contract::{CommandDescriptor, ContentBlock, TurnInput, TurnMode};

pub(super) fn advertise_compact(commands: &mut Vec<CommandDescriptor>) {
    if !commands.iter().any(|command| command.name == "compact") {
        commands.push(CommandDescriptor {
            name: "compact".into(),
            description: Some("Compact conversation context".into()),
            source: Some("builtin".into()),
        });
    }
}

pub(super) fn parse_compact_command(input: &TurnInput) -> Option<Option<String>> {
    if input.mode != TurnMode::Normal {
        return None;
    }
    let parts = input
        .blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    let text = parts.join("\n\n");
    let rest = text.trim().strip_prefix("/compact")?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let instructions = rest.trim();
    Some((!instructions.is_empty()).then(|| instructions.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn normal(parts: &[&str]) -> TurnInput {
        TurnInput {
            mode: TurnMode::Normal,
            blocks: parts
                .iter()
                .map(|text| ContentBlock::Text {
                    text: (*text).into(),
                })
                .collect(),
        }
    }

    #[test]
    fn compact_requires_a_complete_command_word() {
        for (text, expected) in [
            ("/compact", Some(None)),
            (" /compact   ", Some(None)),
            ("/compact focus on tests", Some(Some("focus on tests"))),
            (
                "/compact\u{2003}focus on tests",
                Some(Some("focus on tests")),
            ),
            ("/compact\n first\nsecond\n", Some(Some("first\nsecond"))),
            ("/compaction", None),
            ("/compact-all", None),
            ("please /compact", None),
            ("", None),
        ] {
            assert_eq!(
                parse_compact_command(&normal(&[text])),
                expected.map(|instructions| instructions.map(str::to_owned)),
                "{text:?}"
            );
        }
        assert_eq!(parse_compact_command(&normal(&[])), None);
        assert_eq!(
            parse_compact_command(&normal(&["/compact", "one", "two"])),
            Some(Some("one\n\ntwo".into()))
        );
    }

    #[test]
    fn compact_requires_normal_text_only_input() {
        for mode in [TurnMode::Steer, TurnMode::FollowUp] {
            let mut input = normal(&["/compact"]);
            input.mode = mode;
            assert_eq!(parse_compact_command(&input), None);
        }
        for attachment in [
            ContentBlock::Blob {
                mime_type: "image/png".into(),
                data_base64: String::new(),
            },
            ContentBlock::Resource {
                uri: "file:///test".into(),
                label: None,
                locator: None,
                inline_text: Some("test".into()),
            },
        ] {
            let mut input = normal(&["/compact"]);
            input.blocks.push(attachment);
            assert_eq!(parse_compact_command(&input), None);
        }
    }
}
