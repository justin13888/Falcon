//! What every remote command shares: turning an API failure into a message
//! an operator can act on, and printing an answer.

use std::error::Error as StdError;
use std::fmt::Write as _;

use eyre::{Result, WrapErr as _, eyre};
use falcon_client::{ApiErrorProblem, Error, Nullable, ResponseValue};
use serde::Serialize;
use serde_json::Value;

/// The body of an answer, or the server's own reason for refusing.
pub(super) fn body<T, E>(answer: Result<ResponseValue<T>, Error<E>>) -> Result<T>
where
    E: ApiErrorProblem + StdError + 'static,
{
    answer.map(ResponseValue::into_inner).map_err(|error| {
        let hint = if status(&error) == Some(401) {
            ". Sign in again with `falcon login`, or check the token `--token-env` names"
        } else {
            ""
        };
        eyre!("{}{hint}", describe(&error))
    })
}

/// The status the server answered with, when it answered.
pub(super) fn status<E>(error: &Error<E>) -> Option<u16> {
    error.status().map(|s| s.as_u16())
}

/// `error` in words: the problem detail the server gave, else what went
/// wrong on the way, down to its cause.
pub(super) fn describe<E>(error: &Error<E>) -> String
where
    E: ApiErrorProblem + StdError + 'static,
{
    let Some(status) = status(error) else {
        let mut text = format!("cannot reach the server: {error}");
        let mut cause = error.source();
        while let Some(source) = cause {
            let _ = write!(text, ": {source}");
            cause = source.source();
        }
        return printable(&text);
    };
    let reason = error
        .problem()
        .and_then(|p| p.detail.or(p.title))
        .unwrap_or_else(|| error.to_string());
    let retry = error
        .headers()
        .and_then(|h| h.get("retry-after"))
        .and_then(|v| v.to_str().ok())
        .map(|seconds| format!(" (try again in {seconds} s)"))
        .unwrap_or_default();
    printable(&format!("the server answered {status}: {reason}{retry}"))
}

/// Text from the server or a camera, safe to print: a control character,
/// such as one that starts a terminal escape sequence, is written escaped.
pub(super) fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// Print `value` as the API's JSON.
pub(super) fn print_json(value: &impl Serialize) -> Result<()> {
    let text = serde_json::to_string_pretty(value).wrap_err("writing the answer as JSON")?;
    println!("{text}");
    Ok(())
}

/// Rows asked for at a time: the most the API answers with.
pub(super) const PAGE: u32 = 500;

/// A member of a request: the option's value, or left out.
pub(super) fn sent<T>(option: Option<T>) -> Nullable<T> {
    option.map_or(Nullable::Absent, Nullable::Value)
}

/// Print `rows` in columns under `headings`.
pub(super) fn print_table<const N: usize>(
    headings: [&str; N],
    rows: impl IntoIterator<Item = [String; N]>,
) {
    print!("{}", table(headings, rows));
}

/// `rows` in left-aligned columns under `headings`, each as wide as its
/// widest cell.
pub(super) fn table<const N: usize>(
    headings: [&str; N],
    rows: impl IntoIterator<Item = [String; N]>,
) -> String {
    let mut lines = vec![headings.map(str::to_owned)];
    lines.extend(rows.into_iter().map(|row| row.map(|cell| printable(&cell))));
    let mut widths = [0; N];
    for line in &lines {
        for (width, cell) in widths.iter_mut().zip(line) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut out = String::new();
    for line in &lines {
        let mut text = String::new();
        for (cell, width) in line.iter().zip(widths) {
            let _ = write!(text, "{cell:<width$}  ");
        }
        out.push_str(text.trim_end());
        out.push('\n');
    }
    out
}

/// Print each member of `value` the API gave on a line of its own.
pub(super) fn print_fields(value: &impl Serialize) -> Result<()> {
    let value = serde_json::to_value(value).wrap_err("reading the answer")?;
    let mut lines = String::new();
    fields(&mut lines, "", &value);
    print!("{lines}");
    Ok(())
}

/// One `name: value` line per member of `value`, a nested object's under
/// `prefix.`; a list is written as JSON.
pub(super) fn fields(out: &mut String, prefix: &str, value: &Value) {
    match value {
        Value::Object(members) => {
            for (name, member) in members {
                let name = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}.{name}")
                };
                fields(out, &name, member);
            }
        }
        Value::Null => {}
        Value::String(text) => {
            let _ = writeln!(out, "{prefix}: {}", printable(text));
        }
        other => {
            let _ = writeln!(out, "{prefix}: {}", printable(&other.to_string()));
        }
    }
}
