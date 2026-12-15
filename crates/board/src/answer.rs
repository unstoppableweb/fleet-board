//! JSON question input and the standard-library interactive answer prompt.

use std::io::{self, BufRead as _, IsTerminal as _, Read as _, Write as _};

use anyhow::{Context as _, Result, bail};
use board_core::{
    CoreError, ResolvedWaitAnswer, WaitAnswer, WaitQuestion, render_wait_answers,
    resolve_wait_answers,
};
use board_protocol::ApiError;
use serde::de::DeserializeOwned;

/// Reads JSON from a file or stdin and decodes it through the shared parser.
pub(crate) async fn read_json<T: DeserializeOwned>(source: &str) -> Result<T> {
    let contents = if source == "-" {
        tokio::task::spawn_blocking(|| {
            let mut contents = Vec::new();
            io::stdin().read_to_end(&mut contents)?;
            Ok::<_, io::Error>(contents)
        })
        .await
        .context("read JSON from stdin")??
    } else {
        tokio::fs::read(source)
            .await
            .with_context(|| format!("read JSON from {source}"))?
    };
    parse_json(&contents)
}

/// Parses a JSON question or answer value; future formats can plug in here.
/// The error names the place of the fault, never the text of the input.
fn parse_json<T: DeserializeOwned>(contents: &[u8]) -> Result<T> {
    serde_json::from_slice(contents).map_err(|error| {
        anyhow::Error::new(ApiError::invalid_request(format!(
            "input must be valid JSON (line {}, column {})",
            error.line(),
            error.column()
        )))
    })
}

/// Prompts for each question and returns only after the complete answer is confirmed.
pub(crate) fn prompt(questions: &[WaitQuestion]) -> Result<Vec<WaitAnswer>> {
    if !io::stdin().is_terminal() {
        bail!("--answers is required when stdin is not a terminal");
    }
    let stdin = io::stdin();
    let mut stdin = stdin.lock();
    let mut output = io::stderr().lock();
    let mut input = String::new();
    let mut answers = Vec::with_capacity(questions.len());
    for question in questions {
        answers.push(prompt_answer(
            question,
            None,
            &mut stdin,
            &mut output,
            &mut input,
        )?);
    }

    let resolved: Vec<ResolvedWaitAnswer> = loop {
        let resolved = resolve_wait_answers(questions, answers.clone())?;
        match render_wait_answers(questions, &resolved) {
            Ok(_) => break resolved,
            Err(CoreError::Invalid {
                field: "answers",
                reason,
            }) if reason.starts_with("answer comment is ") && reason.contains(" bytes over ") => {
                writeln!(output, "The answer comment is too large: {reason}.")?;
                let index =
                    prompt_question_to_edit(questions, &mut stdin, &mut output, &mut input)?;
                answers[index] = prompt_answer(
                    &questions[index],
                    Some(&answers[index]),
                    &mut stdin,
                    &mut output,
                    &mut input,
                )?;
            }
            Err(error) => return Err(error.into()),
        }
    };
    writeln!(output, "\n{} answer(s) ready to submit.", resolved.len())?;
    write!(output, "Submit these answers? [y/N] ")?;
    output.flush()?;
    input.clear();
    stdin.read_line(&mut input)?;
    if !matches!(input.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        bail!("answer cancelled");
    }
    Ok(answers)
}

fn prompt_answer(
    question: &WaitQuestion,
    existing: Option<&WaitAnswer>,
    stdin: &mut impl io::BufRead,
    output: &mut impl io::Write,
    input: &mut String,
) -> Result<WaitAnswer> {
    writeln!(
        output,
        "{}\n{}",
        crate::output::safe_text(&question.header),
        crate::output::safe_text(&question.question)
    )?;
    for (index, option) in question.options.iter().enumerate() {
        let recommended = if Some(index) == question.recommended {
            " (recommended)"
        } else {
            ""
        };
        writeln!(
            output,
            "  {}. {}{}",
            index + 1,
            crate::output::safe_text(&option.label),
            recommended
        )?;
        if let Some(description) = &option.description {
            writeln!(output, "     {}", crate::output::safe_text(description))?;
        }
    }
    if existing.is_some() {
        writeln!(output, "Editing this answer; other answers will be kept.")?;
    }

    let selected = if existing.is_some() && question.options.is_empty() {
        existing.map_or_else(Vec::new, |answer| answer.selected.clone())
    } else {
        let hint = if question.multi_select {
            "option numbers separated by commas"
        } else {
            "one option number"
        };
        loop {
            if question.options.is_empty() {
                write!(output, "Press Enter to answer with freeform: ")?;
            } else if existing.is_some() {
                write!(
                    output,
                    "Select {hint}, Enter to keep the current selection, or '-' for freeform only: "
                )?;
            } else {
                write!(
                    output,
                    "Select {hint}, or press Enter to answer with freeform: "
                )?;
            }
            output.flush()?;
            read_prompt_line(stdin, input)?;
            let trimmed = input.trim();
            if existing.is_some() && trimmed.is_empty() {
                break existing.map_or_else(Vec::new, |answer| answer.selected.clone());
            }
            if existing.is_some() && trimmed == "-" {
                break Vec::new();
            }
            if trimmed.is_empty() {
                break Vec::new();
            }
            let parsed = trimmed
                .split(',')
                .map(|value| value.trim().parse::<usize>())
                .collect::<std::result::Result<Vec<_>, _>>();
            let Ok(values) = parsed else {
                writeln!(output, "Enter option numbers, separated by commas.")?;
                continue;
            };
            let Some(values) = values
                .into_iter()
                .map(|value| value.checked_sub(1))
                .collect::<Option<Vec<_>>>()
            else {
                writeln!(output, "Option numbers start at 1.")?;
                continue;
            };
            let valid = !values.is_empty()
                && (question.multi_select || values.len() == 1)
                && values.iter().all(|value| *value < question.options.len())
                && values
                    .iter()
                    .copied()
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
                    == values.len();
            if valid {
                break values;
            }
            writeln!(output, "That selection is not valid for this question.")?;
        }
    };

    let freeform = loop {
        match existing {
            Some(_) => write!(
                output,
                "Freeform answer (Enter to keep current, '-' to clear): "
            )?,
            None if selected.is_empty() => write!(
                output,
                "Freeform answer (required when no option is selected): "
            )?,
            None => write!(output, "Additional explanation (optional): ")?,
        }
        output.flush()?;
        read_prompt_line(stdin, input)?;
        let trimmed = input.trim();
        let freeform = match existing {
            Some(answer) if trimmed.is_empty() => answer.freeform.clone(),
            Some(_) if trimmed == "-" => None,
            Some(_) => Some(trimmed.to_owned()),
            None => (!trimmed.is_empty()).then(|| trimmed.to_owned()),
        };
        if freeform
            .as_ref()
            .is_some_and(|answer| answer.len() > board_core::limits::MAX_WAIT_ANSWER_FREEFORM_BYTES)
        {
            writeln!(
                output,
                "Freeform answer exceeds the {}-byte (2 KiB) limit.",
                board_core::limits::MAX_WAIT_ANSWER_FREEFORM_BYTES
            )?;
            continue;
        }
        if selected.is_empty() && freeform.is_none() {
            writeln!(
                output,
                "A non-blank explanation is required when no option is selected."
            )?;
            continue;
        }
        if let Err(error) = resolve_wait_answers(
            std::slice::from_ref(question),
            vec![WaitAnswer {
                question_id: question.id.clone(),
                selected: selected.clone(),
                freeform: freeform.clone(),
            }],
        ) {
            writeln!(output, "That answer is invalid: {error}. Please try again.")?;
            continue;
        }
        break freeform;
    };

    Ok(WaitAnswer {
        question_id: question.id.clone(),
        selected,
        freeform,
    })
}

fn prompt_question_to_edit(
    questions: &[WaitQuestion],
    stdin: &mut impl io::BufRead,
    output: &mut impl io::Write,
    input: &mut String,
) -> Result<usize> {
    loop {
        writeln!(
            output,
            "Choose a question to edit; other answers will be kept:"
        )?;
        for (index, question) in questions.iter().enumerate() {
            writeln!(
                output,
                "  {}. {}",
                index + 1,
                crate::output::safe_text(&question.header)
            )?;
        }
        write!(output, "Question number [1-{}]: ", questions.len())?;
        output.flush()?;
        read_prompt_line(stdin, input)?;
        let Ok(number) = input.trim().parse::<usize>() else {
            writeln!(output, "Enter a question number.")?;
            continue;
        };
        let Some(index) = number
            .checked_sub(1)
            .filter(|index| *index < questions.len())
        else {
            writeln!(output, "That question number is out of range.")?;
            continue;
        };
        return Ok(index);
    }
}

fn read_prompt_line(stdin: &mut impl io::BufRead, input: &mut String) -> Result<()> {
    input.clear();
    if stdin.read_line(input)? == 0 {
        bail!("answer cancelled");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use board_core::{WaitOption, resolve_wait_answers};

    use super::{WaitAnswer, WaitQuestion, prompt_answer};

    #[test]
    fn invalid_control_freeform_reprompts_and_keeps_prior_answer_and_selection() {
        let questions = vec![
            WaitQuestion {
                id: "prior".to_owned(),
                header: "Prior answer".to_owned(),
                question: "What should we remember?".to_owned(),
                options: Vec::new(),
                multi_select: false,
                recommended: None,
                context: None,
            },
            WaitQuestion {
                id: "choice".to_owned(),
                header: "Choice".to_owned(),
                question: "Which option should we keep?".to_owned(),
                options: vec![WaitOption {
                    label: "Keep".to_owned(),
                    description: None,
                }],
                multi_select: false,
                recommended: None,
                context: None,
            },
        ];
        let mut input =
            Cursor::new(b"\nEarlier answer.\n1\nWrong \x1b[D\nCorrect explanation.\n".to_vec());
        let mut output = Vec::new();
        let mut line = String::new();
        let mut answers: Vec<WaitAnswer> = Vec::with_capacity(questions.len());
        for question in &questions {
            answers.push(
                prompt_answer(question, None, &mut input, &mut output, &mut line)
                    .expect("valid answer after correcting freeform input"),
            );
        }

        let prompt = String::from_utf8(output).expect("prompt is UTF-8");
        assert!(prompt.contains(
            "That answer is invalid: invalid answers.freeform: must not contain control characters. Please try again."
        ));
        assert_eq!(
            prompt.matches("Additional explanation (optional):").count(),
            2
        );

        assert_eq!(answers[0].freeform.as_deref(), Some("Earlier answer."));
        assert_eq!(answers[1].selected, vec![0]);
        assert_eq!(answers[1].freeform.as_deref(), Some("Correct explanation."));
        let resolved = resolve_wait_answers(&questions, answers).expect("complete answer set");
        assert_eq!(resolved[0].freeform.as_deref(), Some("Earlier answer."));
        assert_eq!(resolved[1].selected[0].label, "Keep");
        assert_eq!(
            resolved[1].freeform.as_deref(),
            Some("Correct explanation.")
        );
    }
}
