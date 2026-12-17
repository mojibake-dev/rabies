//! rabies: Lyssa's own questions (the plan tool's `ask_user`), drawn as Claude Code draws
//! its questions (<https://code.claude.com/docs/en/agent-sdk/user-input>): each option on
//! its own lines with what it means under it, a radio mark where one is picked and a box
//! where any are, and a row to answer in the user's own words, typed into in place. An
//! extension's form is drawn as goose draws it.

use super::super::ElicitationInput;
use super::{discard_events, input_closed, next_key, RawMode};
use cliclack::StringCursor;
use console::{style, Term};
use crossterm::event::{KeyCode, KeyModifiers};
use goose::agents::platform_extensions::plan::OWN_ANSWER;
use rmcp::model::ElicitationAction;
use serde_json::Value;
use std::collections::HashMap;
use std::io;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// One option: the answer it gives, and what choosing it means.
struct Choice {
    value: String,
    means: Option<String>,
}

/// A question as the plan tool asks it ([`Question::from_schema`]).
pub(in crate::session::elicitation) struct Question {
    field: String,
    asked: String,
    choices: Vec<Choice>,
    /// The row typed into, with what it says until something is typed.
    own_words: Option<String>,
    /// Any of the options may be picked, not one.
    many: bool,
    /// Nothing need be answered: a Skip row where one is picked.
    skippable: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Row {
    Choice(usize),
    OwnWords,
    Skip,
}

impl Question {
    /// The question a plan tool schema asks: one field, a string from options or of free
    /// text, or a list of options where any may be picked. `None` for any other form.
    pub(in crate::session::elicitation) fn from_schema(
        asked: &str,
        schema: &Value,
    ) -> Option<Self> {
        let properties = schema.get("properties")?.as_object()?;
        if properties.len() != 1 {
            return None;
        }
        let (field, spec) = properties.iter().next()?;
        let required = schema
            .get("required")
            .and_then(Value::as_array)
            .is_some_and(|required| required.iter().any(|name| name.as_str() == Some(field)));
        let (many, listed) = match spec.get("type").and_then(Value::as_str).unwrap_or("string") {
            "array" => {
                let items = spec.get("items")?;
                (true, items.get("anyOf").or_else(|| items.get("oneOf")))
            }
            "string" => (false, spec.get("oneOf")),
            _ => return None,
        };
        let mut choices = Vec::new();
        let mut own_words = None;
        match listed.and_then(Value::as_array) {
            Some(listed) => {
                for choice in listed {
                    let value = choice.get("const")?.as_str()?;
                    if value == OWN_ANSWER {
                        let title = choice.get("title").and_then(Value::as_str);
                        own_words = Some(title.unwrap_or("Something else").to_string());
                        continue;
                    }
                    let means = choice
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|means| !means.is_empty())
                        .map(str::to_string);
                    choices.push(Choice {
                        value: value.to_string(),
                        means,
                    });
                }
            }
            None if !many && spec.get("enum").is_none() && spec.get("format").is_none() => {
                let placeholder = spec.get("description").and_then(Value::as_str);
                own_words = Some(placeholder.unwrap_or("Type your answer").to_string());
            }
            None => return None,
        }
        if choices.is_empty() && own_words.is_none() {
            return None;
        }
        Some(Self {
            field: field.clone(),
            asked: asked.to_string(),
            choices,
            own_words,
            many,
            skippable: !required,
        })
    }

    fn rows(&self) -> Vec<Row> {
        let mut rows: Vec<Row> = (0..self.choices.len()).map(Row::Choice).collect();
        if self.own_words.is_some() {
            rows.push(Row::OwnWords);
        }
        if self.skippable && !self.many {
            rows.push(Row::Skip);
        }
        rows
    }
}

/// What the question came to.
enum Answer {
    Given(Vec<String>),
    Skipped,
}

/// Asks `question` and waits for its answer; `None` in the input's action when the user
/// stops answering (Esc or Ctrl+C).
pub(in crate::session::elicitation) fn ask(
    question: &Question,
    cancel: &CancellationToken,
) -> io::Result<ElicitationInput> {
    let term = Term::stderr();
    let width = usize::from(term.size().1).max(20);
    let kind = if question.many {
        "pick any"
    } else if question.choices.is_empty() {
        "in your own words"
    } else {
        "pick one"
    };
    term.write_line("")?;
    for (n, line) in textwrap::wrap(&super::super::display_field(&question.asked), width - 4)
        .iter()
        .enumerate()
    {
        let kind = if n == 0 {
            format!("  {}", style(kind).dim())
        } else {
            String::new()
        };
        term.write_line(&format!("  {}{kind}", style(line).bold()))?;
    }
    term.write_line("")?;

    let answer = {
        let _raw_mode = RawMode::enter()?;
        // The use-dev-tty reader honors its poll timeout when stdin is nonblocking.
        let mut stdin = super::super::cancellable_stdin::Input::new(io::stdin().lock(), cancel)?;
        let answer = choose(&term, question, cancel);
        if !input_closed()? {
            stdin.discard_terminal_input()?;
            // A nonzero timeout lets the use-dev-tty reader visit its parser queue.
            discard_events(Duration::from_millis(1))?;
        }
        answer?
    };

    let given = |answers: Vec<String>| {
        let value = if question.many {
            Value::Array(answers.into_iter().map(Value::String).collect())
        } else {
            Value::String(answers.into_iter().next().unwrap_or_default())
        };
        ElicitationInput {
            action: ElicitationAction::Accept,
            user_data: HashMap::from([(question.field.clone(), value)]),
        }
    };
    Ok(match answer {
        Some(Answer::Given(answers)) => given(answers),
        Some(Answer::Skipped) => ElicitationInput {
            action: ElicitationAction::Accept,
            user_data: HashMap::new(),
        },
        None => ElicitationInput {
            action: ElicitationAction::Cancel,
            user_data: HashMap::new(),
        },
    })
}

/// The list, drawn and redrawn until an answer is given, and then left as that answer.
fn choose(
    term: &Term,
    question: &Question,
    cancel: &CancellationToken,
) -> io::Result<Option<Answer>> {
    let rows = question.rows();
    let own_row = rows.iter().position(|row| *row == Row::OwnWords);
    let mut at = 0;
    let mut ticked = vec![false; question.choices.len()];
    let mut text = StringCursor::default();
    let mut drawn = 0;
    let answer = loop {
        if drawn > 0 {
            term.clear_last_lines(drawn)?;
        }
        let lines = draw(term, question, &rows, at, &ticked, &text);
        for line in &lines {
            term.write_str(&format!("{line}\r\n"))?;
        }
        drawn = lines.len();

        let Some(key) = next_key(cancel)? else {
            break None;
        };
        let row = rows[at];
        let writing = row == Row::OwnWords;
        let typed = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Up => at = at.saturating_sub(1),
            KeyCode::Down | KeyCode::Tab => at = (at + 1).min(rows.len() - 1),
            KeyCode::Enter => {
                let typed_text = text.to_string().trim().to_string();
                if question.many {
                    let mut answers: Vec<String> = question
                        .choices
                        .iter()
                        .zip(&ticked)
                        .filter(|(_, ticked)| **ticked)
                        .map(|(choice, _)| choice.value.clone())
                        .collect();
                    if !typed_text.is_empty() {
                        answers.push(typed_text);
                    }
                    // Enter with nothing ticked picks the option it is on.
                    if answers.is_empty() {
                        if let Row::Choice(index) = row {
                            answers.push(question.choices[index].value.clone());
                        }
                    }
                    if !answers.is_empty() {
                        break Some(Answer::Given(answers));
                    }
                    if question.skippable && !writing {
                        break Some(Answer::Skipped);
                    }
                } else {
                    match row {
                        Row::Choice(index) => {
                            break Some(Answer::Given(vec![question.choices[index].value.clone()]))
                        }
                        Row::OwnWords if !typed_text.is_empty() => {
                            break Some(Answer::Given(vec![typed_text]))
                        }
                        Row::OwnWords => {}
                        Row::Skip => break Some(Answer::Skipped),
                    }
                }
            }
            KeyCode::Char(' ') if question.many && !writing => {
                if let Row::Choice(index) = row {
                    ticked[index] = !ticked[index];
                }
            }
            // Typing goes into the row for the user's own words, from any row.
            KeyCode::Char(value) if typed && own_row.is_some() && (writing || value != ' ') => {
                at = own_row.unwrap_or(at);
                text.insert(value);
            }
            KeyCode::Backspace if writing => text.delete_left(),
            KeyCode::Delete if writing => text.delete_right(),
            KeyCode::Left if writing => text.move_left(),
            KeyCode::Right if writing => text.move_right(),
            KeyCode::Home if writing => text.move_home(),
            KeyCode::End if writing => text.move_end(),
            KeyCode::Home => at = 0,
            KeyCode::End => at = rows.len() - 1,
            _ => {}
        }
    };

    // What was answered stays, under its question; the list goes.
    term.clear_last_lines(drawn)?;
    let shown = match &answer {
        Some(Answer::Given(answers)) => Some(style(answers.join(", ")).to_string()),
        Some(Answer::Skipped) => Some(style("Skipped".to_string()).dim().to_string()),
        None => None,
    };
    if let Some(shown) = shown {
        let width = usize::from(term.size().1).max(20);
        let shown = console::truncate_str(&shown, width - 6, "\u{2026}").into_owned();
        term.write_str(&format!("  \u{203A} {shown}\r\n"))?;
    }
    Ok(answer)
}

/// The list's lines: each row with its mark and what it means under it, a blank line
/// between rows, kept to the terminal's height around the row the user is on, then the
/// keys.
fn draw(
    term: &Term,
    question: &Question,
    rows: &[Row],
    at: usize,
    ticked: &[bool],
    text: &StringCursor,
) -> Vec<String> {
    let (height, width) = term.size();
    let width = usize::from(width).max(20);
    let mut lines: Vec<String> = Vec::new();
    let mut here = (0, 0);
    for (index, row) in rows.iter().enumerate() {
        if index > 0 {
            lines.push(String::new());
        }
        let first = lines.len();
        let on = index == at;
        let pointer = if on { "\u{203A}" } else { " " };
        let mark = match (question.many, row) {
            (true, Row::Choice(choice)) if ticked[*choice] => "\u{25FC}",
            (true, Row::OwnWords) if !text.is_empty() => "\u{25FC}",
            (true, _) => "\u{25FB}",
            (false, _) if on => "\u{25CF}",
            (false, _) => "\u{25CB}",
        };
        let room = width.saturating_sub(8);
        let label = match row {
            Row::Choice(choice) => {
                let label =
                    console::truncate_str(&question.choices[*choice].value, room, "\u{2026}");
                if on {
                    style(label.into_owned()).bold().to_string()
                } else {
                    label.into_owned()
                }
            }
            Row::OwnWords => typed_row(
                text,
                question.own_words.as_deref().unwrap_or_default(),
                on,
                room,
            ),
            Row::Skip => style("Skip".to_string()).dim().to_string(),
        };
        lines.push(format!("  {pointer} {mark} {label}"));
        if let Row::Choice(choice) = row {
            if let Some(means) = &question.choices[*choice].means {
                for line in textwrap::wrap(means, room.max(10)) {
                    lines.push(format!("      {}", style(line).dim()));
                }
            }
        }
        if on {
            here = (first, lines.len());
        }
    }

    // A list taller than the terminal shows the part around the row the user is on.
    let room = usize::from(height).saturating_sub(4).max(3);
    if lines.len() > room {
        let top = here
            .0
            .saturating_sub(1)
            .min(lines.len() - room)
            .max(here.1.saturating_sub(room));
        lines = lines[top..top + room].to_vec();
    }

    let keys = if question.many {
        "\u{2191}\u{2193} to move \u{00B7} space to tick \u{00B7} enter to send \u{00B7} type to answer in your own words \u{00B7} esc to stop"
    } else {
        "\u{2191}\u{2193} to move \u{00B7} enter to choose \u{00B7} type to answer in your own words \u{00B7} esc to stop"
    };
    let keys = if question.own_words.is_some() {
        keys.to_string()
    } else {
        keys.replace(" \u{00B7} type to answer in your own words", "")
    };
    lines.push(String::new());
    lines.push(format!(
        "    {}",
        style(console::truncate_str(
            &keys,
            width.saturating_sub(5),
            "\u{2026}"
        ))
        .dim()
    ));
    lines
}

/// The row typed into, in `room` columns: what it says until something is typed, dim,
/// then what is typed, the cursor shown on it while the row is picked and kept in view.
fn typed_row(text: &StringCursor, placeholder: &str, on: bool, room: usize) -> String {
    if text.is_empty() {
        let placeholder = console::truncate_str(placeholder, room.saturating_sub(1), "\u{2026}");
        let placeholder = style(placeholder.into_owned()).dim();
        return if on {
            format!("{}{placeholder}", style(" ").reverse())
        } else {
            placeholder.to_string()
        };
    }
    let chars: Vec<char> = text.to_string().chars().collect();
    let cursor = text.split().0.chars().count();
    let room = room.max(3);
    // The text from where the cursor stays in view, an ellipsis for what is cut before.
    let first = (cursor + 2).saturating_sub(room);
    let mut row = String::new();
    let mut shown = 0;
    if first > 0 {
        row.push('\u{2026}');
        shown = 1;
    }
    for index in first + usize::from(first > 0)..=chars.len() {
        if shown >= room {
            break;
        }
        match chars.get(index) {
            Some(value) if on && index == cursor => {
                row.push_str(&style(value).reverse().to_string())
            }
            Some(value) => row.push(*value),
            None if on && index == cursor => row.push_str(&style(" ").reverse().to_string()),
            None => {}
        }
        shown += 1;
    }
    row
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan_question(many: bool) -> Value {
        let choices = serde_json::json!([
            {"const": "Erase", "title": "Erase: the whole drive", "description": "the whole drive"},
            {"const": "Keep", "title": "Keep"},
            {"const": OWN_ANSWER, "title": "Something else (in my own words)"},
        ]);
        let answer = if many {
            serde_json::json!({"type": "array", "items": {"anyOf": choices}})
        } else {
            serde_json::json!({"type": "string", "oneOf": choices})
        };
        serde_json::json!({"type": "object", "properties": {"answer": answer}, "required": ["answer"]})
    }

    #[test]
    fn a_plan_question_is_read_as_its_options_what_they_mean_and_the_users_own_words() {
        let one = Question::from_schema("Erase it?", &plan_question(false)).unwrap();
        assert!(!one.many && !one.skippable);
        assert_eq!(one.choices.len(), 2);
        assert_eq!(one.choices[0].value, "Erase");
        assert_eq!(one.choices[0].means.as_deref(), Some("the whole drive"));
        assert_eq!(one.choices[1].means, None);
        assert_eq!(
            one.own_words.as_deref(),
            Some("Something else (in my own words)")
        );
        assert!(one.rows() == [Row::Choice(0), Row::Choice(1), Row::OwnWords]);

        let any = Question::from_schema("Which checks?", &plan_question(true)).unwrap();
        assert!(any.many);
        assert_eq!(any.choices.len(), 2);

        let open = serde_json::json!({
            "type": "object",
            "properties": {"answer": {"type": "string", "description": "Type your answer"}},
        });
        let open = Question::from_schema("Which host?", &open).unwrap();
        assert!(open.choices.is_empty() && open.skippable);
        assert!(open.rows() == [Row::OwnWords, Row::Skip]);

        // Any other form is goose's to draw.
        let two = serde_json::json!({"type": "object", "properties": {"a": {"type": "string"}, "b": {"type": "string"}}});
        assert!(Question::from_schema("", &two).is_none());
        let number = serde_json::json!({"type": "object", "properties": {"n": {"type": "number"}}});
        assert!(Question::from_schema("", &number).is_none());
    }

    #[test]
    fn the_typed_row_shows_its_placeholder_until_something_is_typed() {
        let mut text = StringCursor::default();
        let empty =
            console::strip_ansi_codes(&typed_row(&text, "Type your answer", false, 40)).to_string();
        assert_eq!(empty, "Type your answer");
        "keep it".chars().for_each(|c| text.insert(c));
        let typed =
            console::strip_ansi_codes(&typed_row(&text, "Type your answer", true, 40)).to_string();
        assert_eq!(typed, "keep it ");
        let long: String = "x".repeat(60);
        let mut text = StringCursor::default();
        long.chars().for_each(|c| text.insert(c));
        let cut = console::strip_ansi_codes(&typed_row(&text, "", true, 20)).to_string();
        assert!(
            cut.starts_with('\u{2026}') && cut.chars().count() <= 20,
            "{cut}"
        );
    }
}
