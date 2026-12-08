use crate::cli::ImportMessageFormat;
use crate::config::Config;
use anyhow::{Context, Result};
use csv::ReaderBuilder;
use database::{Backend, Database, Message, NewMessage};

/// Import messages from stdin lines
pub fn read_messages_stdin<Stdin>(stdin: Stdin, format: ImportMessageFormat) -> Vec<NewMessage>
where
    Stdin: std::io::BufRead,
{
    let lines = stdin.lines().filter_map(|result| match result {
        Ok(line) if !line.is_empty() => Some(line),
        _ => None,
    });

    match format {
        ImportMessageFormat::Json => lines
            .map(|line| {
                serde_json::from_str(&line)
                    .with_context(|| format!("Failed to parse line as JSON:\n{line}"))
            })
            .collect::<Vec<Result<NewMessage>>>(),
        ImportMessageFormat::Tsv => {
            // ReaderBuilder needs a header row for the state column to be optional
            let lines = lines.collect::<Vec<_>>();
            let tsv = format!("mailbox\tcontent\tstate\n{}", lines.join("\n"));
            ReaderBuilder::new()
                .has_headers(true)
                .flexible(true)
                .delimiter(b'\t')
                .from_reader(tsv.as_bytes())
                .deserialize()
                .enumerate()
                .map(|(index, result)| {
                    result.with_context(|| {
                        format!(
                            "Failed to parse line as TSV:\n{}",
                            lines.get(index).unwrap_or(&String::new())
                        )
                    })
                })
                .collect::<Vec<Result<NewMessage>>>()
        }
    }
    .into_iter()
    .filter_map(|result| match result {
        Ok(message) => Some(message),
        Err(err) => {
            // Print an error if there was an error, keeping the other valid lines
            eprintln!("{err:?}");
            None
        }
    })
    .collect()
}

/// Add multiple messages to the database
pub async fn import_messages<B: Backend>(
    db: &Database<B>,
    config: Option<&Config>,
    new_messages: Vec<NewMessage>,
) -> Result<Vec<Message>> {
    let messages = db
        .add_messages(
            new_messages
                .into_iter()
                .filter_map(|message| match config.as_ref() {
                    Some(config) => config.apply_override(message),
                    None => Some(message),
                })
                .collect(),
        )
        .await?;
    Ok(messages)
}

#[cfg(test)]
mod tests {
    use database::State;

    use super::*;

    #[test]
    fn test_empty() {
        let stdin = "";
        assert_eq!(
            read_messages_stdin(stdin.as_bytes(), ImportMessageFormat::Tsv),
            [] as [database::NewMessage; 0]
        );
        assert_eq!(
            read_messages_stdin(stdin.as_bytes(), ImportMessageFormat::Json),
            [] as [database::NewMessage; 0]
        );
    }

    #[test]
    fn test_tsv() {
        let stdin = "1\na\tb\nfoo\tbar\tread\nA\tB\tC\tD";
        assert_eq!(
            read_messages_stdin(stdin.as_bytes(), ImportMessageFormat::Tsv),
            vec![
                NewMessage {
                    mailbox: "a".try_into().unwrap(),
                    content: String::from("b"),
                    state: None
                },
                NewMessage {
                    mailbox: "foo".try_into().unwrap(),
                    content: String::from("bar"),
                    state: Some(State::Read)
                }
            ]
        );
    }

    #[test]
    fn test_json() {
        let stdin = r#"{"mailbox":"1"}
{"mailbox":"a","content":"b"}
{"mailbox":"foo","content":"bar","state":"read"}
{"mailbox":"A","content":"B","unknown":"C"}"#;
        assert_eq!(
            read_messages_stdin(stdin.as_bytes(), ImportMessageFormat::Json),
            vec![
                NewMessage {
                    mailbox: "a".try_into().unwrap(),
                    content: String::from("b"),
                    state: None
                },
                NewMessage {
                    mailbox: "foo".try_into().unwrap(),
                    content: String::from("bar"),
                    state: Some(State::Read)
                }
            ]
        );
    }
}
