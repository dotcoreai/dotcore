//! A model deployment's launch command as the operator reads it, and the custom arguments they
//! add at its end.
//!
//! The command comes from the server's preview of the deployment; values the runtime only knows at
//! launch, such as the engine's path, show as named placeholders. Custom arguments are typed as a
//! command line and split with shell word rules, the same rules the console uses, so a command
//! pasted from either reads back as the same arguments.

use dotcore_proto::dotcore::model::v1::{
    PortableModelLaunchPlan, portable_model_launch_argument_token::Value,
};

/// The launch command, one flag per line with its values after it, every line but the last
/// ending in a shell continuation. The executable and what precedes the first flag make the
/// first line.
pub(super) fn command_lines(plan: &PortableModelLaunchPlan) -> Vec<String> {
    let mut lines: Vec<Vec<String>> = Vec::new();
    for token in &plan.arguments {
        let (text, placeholder) = match &token.value {
            Some(Value::Literal(text)) => (quote_argument(text), false),
            Some(Value::ArtifactBindingId(id)) => (format!("{{artifact:{id}}}"), true),
            Some(Value::EngineExecutable(_)) => ("{engine.executable}".to_owned(), true),
            Some(Value::ServiceHost(service)) => (format!("{{service:{service}.host}}"), true),
            Some(Value::ServicePort(service)) => (format!("{{service:{service}.port}}"), true),
            Some(Value::CustomArgumentIndex(_) | Value::PrivateLiteral(_)) => {
                ("<redacted>".to_owned(), true)
            }
            None => ("<missing argument>".to_owned(), true),
        };
        // A negative number, such as -1, is a value that stays on its flag's line.
        let flag = !placeholder
            && text.starts_with('-')
            && text
                .chars()
                .nth(1)
                .is_some_and(|next| !next.is_ascii_digit());
        match lines.last_mut() {
            Some(line) if !flag => line.push(text),
            _ => lines.push(vec![text]),
        }
    }
    let count = lines.len();
    lines
        .into_iter()
        .enumerate()
        .map(|(index, line)| {
            let line = line.join(" ");
            if index + 1 < count {
                format!("{line} \\")
            } else {
                line
            }
        })
        .collect()
}

/// Splits custom arguments typed as a command line into argument tokens, as a shell would:
/// whitespace separates tokens, single quotes keep their text as is, double quotes keep spaces and
/// take a backslash before `"` or `\`, and a backslash outside quotes keeps the next character.
pub(super) fn split_arguments(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut token = String::new();
    // Whether a token has started, so a quoted empty argument still counts.
    let mut started = false;
    let mut quote = None;
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        match quote {
            Some('\'') if character == '\'' => quote = None,
            Some('\'') => token.push(character),
            Some(_) if character == '"' => quote = None,
            Some(_) if character == '\\' && matches!(characters.peek(), Some('"' | '\\')) => {
                token.extend(characters.next());
            }
            Some(_) => token.push(character),
            None if character.is_whitespace() => {
                if started {
                    tokens.push(std::mem::take(&mut token));
                }
                started = false;
            }
            None if character == '\'' || character == '"' => {
                quote = Some(character);
                started = true;
            }
            None if character == '\\' && characters.peek().is_some() => {
                token.extend(characters.next());
                started = true;
            }
            None => {
                token.push(character);
                started = true;
            }
        }
    }
    if started {
        tokens.push(token);
    }
    tokens
}

/// Argument tokens as one command line that [`split_arguments`] reads back unchanged.
pub(super) fn join_arguments(tokens: &[String]) -> String {
    tokens
        .iter()
        .map(|token| quote_argument(token))
        .collect::<Vec<_>>()
        .join(" ")
}

/// One argument as a shell reads it back: as is when plain, otherwise single-quoted.
fn quote_argument(token: &str) -> String {
    if !token.is_empty()
        && !token
            .chars()
            .any(|character| character.is_whitespace() || matches!(character, '\'' | '"' | '\\'))
    {
        return token.to_owned();
    }
    format!("'{}'", token.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::model::v1::PortableModelLaunchArgumentToken;

    use super::*;

    #[test]
    fn the_command_puts_each_flag_on_its_line_with_placeholders_for_launch_values() {
        let plan = PortableModelLaunchPlan {
            arguments: [
                Value::EngineExecutable(Default::default()),
                Value::Literal("--model".into()),
                Value::ArtifactBindingId("weights".into()),
                Value::Literal("--host".into()),
                Value::ServiceHost("api".into()),
                Value::Literal("--port".into()),
                Value::ServicePort("api".into()),
                Value::Literal("--seed".into()),
                Value::Literal("-1".into()),
                Value::Literal("--chat-template".into()),
                Value::Literal("a b".into()),
            ]
            .into_iter()
            .map(|value| PortableModelLaunchArgumentToken { value: Some(value) })
            .collect(),
            ..PortableModelLaunchPlan::default()
        };

        assert_eq!(
            command_lines(&plan),
            [
                "{engine.executable} \\",
                "--model {artifact:weights} \\",
                "--host {service:api.host} \\",
                "--port {service:api.port} \\",
                "--seed -1 \\",
                "--chat-template 'a b'",
            ]
        );
    }

    #[test]
    fn arguments_split_with_shell_word_rules() {
        let cases = [
            (
                "--temp 0.7  --top-k 40",
                vec!["--temp", "0.7", "--top-k", "40"],
            ),
            (
                r#"--prompt 'it''s' --stop "a \"b\" \\ c" plain\ space"#,
                vec!["--prompt", "its", "--stop", r#"a "b" \ c"#, "plain space"],
            ),
            ("--empty '' \"\"", vec!["--empty", "", ""]),
            ("", vec![]),
            ("--unterminated 'a b", vec!["--unterminated", "a b"]),
        ];
        for (text, tokens) in cases {
            assert_eq!(split_arguments(text), tokens, "{text}");
        }
    }

    #[test]
    fn joined_arguments_read_back_as_the_same_tokens() {
        let tokens = ["--temp", "0.7", "a b", "it's", "", r"back\slash", "\"q\""]
            .map(str::to_owned)
            .to_vec();

        let joined = join_arguments(&tokens);

        assert_eq!(
            joined,
            r#"--temp 0.7 'a b' 'it'\''s' '' 'back\slash' '"q"'"#
        );
        assert_eq!(split_arguments(&joined), tokens);
    }
}
