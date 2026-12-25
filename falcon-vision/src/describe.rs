//! Pictures described in a sentence (adr/0083): what the model is asked, and
//! what of its answer is kept.
//!
//! The model writes a token at a time, and [`Vocabulary`] says which tokens
//! it may choose from: lowercase words and the punctuation of a sentence. No
//! capital, digit or quote can be written, so a sign, a plate or a name on a
//! jersey is not copied out.

mod smolvlm;

use std::collections::HashMap;

use async_trait::async_trait;
use bytes::Bytes;
use image::{RgbImage, imageops};
use ndarray::Array5;

use crate::error::CvError;

pub use self::smolvlm::OrtSmolVlm;

/// Says in a sentence what a picture shows.
#[async_trait]
pub trait Describer: Send + Sync + 'static {
    /// One English sentence about a JPEG or PNG file, or `None` when the
    /// model says nothing of it. It may be wrong, and names nobody.
    ///
    /// # Errors
    ///
    /// [`CvError::Image`] when the file does not decode, and any other error
    /// when the model fails.
    async fn describe(&self, file: Bytes) -> Result<Option<String>, CvError>;
}

/// Side of the square picture the model sees.
const SIDE: u32 = 512;
/// Tokens that stand for one picture.
const PICTURE_TOKENS: usize = 64;
/// The token each of them has.
const PICTURE: i64 = 49_190;
/// The token that ends an answer.
const END: i64 = 49_279;
/// Tokens the model chooses from, the last of which are not in the
/// vocabulary file.
const CHOICES: usize = 49_280;
/// The most tokens an answer has.
const MOST_TOKENS: usize = 40;

/// What the model is asked, in its tokens: its chat format around
/// "Describe this image in one sentence.", the picture between the two
/// parts. The answer is begun for it, so that it goes on in lowercase and in
/// one style. The special tokens are 1, 49152, 49189 and [`END`].
const BEFORE_PICTURE: [i64; 5] = [1, 11_126, 42, 49_189, 49_152];
const AFTER_PICTURE: [i64; 16] = [
    49_189, 37_964, 451, 2_443, 281, 582, 6_330, 30, END, 198, 9_519, 9_531, 42, 378, 2_443, 2_744,
];
/// The words of [`BEFORE_PICTURE`] and [`AFTER_PICTURE`], as the vocabulary
/// spells them.
const ASKED: &str =
    "<|im_start|>User:DescribeĠthisĠimageĠinĠoneĠsentence.ĊAssistant:ĠTheĠimageĠshows";
/// What the vocabulary spells a space as.
const SPACE: char = 'Ġ';

/// The tokens the model is asked with.
fn question() -> Vec<i64> {
    let picture = std::iter::repeat_n(PICTURE, PICTURE_TOKENS);
    BEFORE_PICTURE
        .into_iter()
        .chain(picture)
        .chain(AFTER_PICTURE)
        .collect()
}

/// `image` as the model's input, `(1, 1, 3, 512, 512)` from -1 to 1. Like
/// the pictures the model was trained on, one that is not square is
/// stretched.
fn picture_input(image: &RgbImage) -> Array5<f32> {
    let scaled = imageops::resize(image, SIDE, SIDE, imageops::FilterType::Lanczos3);
    let mut input = Array5::zeros((1, 1, 3, SIDE as usize, SIDE as usize));
    for (x, y, pixel) in scaled.enumerate_pixels() {
        for (channel, value) in pixel.0.iter().enumerate() {
            if let Some(cell) = input.get_mut((0, 0, channel, y as usize, x as usize)) {
                *cell = f32::from(*value) / 127.5 - 1.0;
            }
        }
    }
    input
}

/// Whether a token spelled `piece` may be written: a word or part of one, or
/// one of a sentence's marks.
fn is_plain(piece: &str) -> bool {
    if matches!(piece, "," | "." | "-" | "'s") {
        return true;
    }
    let word = piece.strip_prefix(SPACE).unwrap_or(piece);
    !word.is_empty() && word.bytes().all(|b| b.is_ascii_lowercase())
}

/// The model's tokens that may be written, by id.
struct Vocabulary(Vec<Option<String>>);

impl Vocabulary {
    /// Read a `vocab.json`: every token's spelling and id.
    ///
    /// # Errors
    ///
    /// When it is no such file, or not of the model that [`question`] is
    /// written for.
    fn parse(json: &str) -> Result<Self, String> {
        let ids: HashMap<String, usize> = serde_json::from_str(json).map_err(|e| e.to_string())?;
        let mut pieces: Vec<Option<String>> = vec![None; CHOICES];
        for (piece, id) in ids {
            *pieces
                .get_mut(id)
                .ok_or_else(|| format!("token {id} is not one of the model's"))? = Some(piece);
        }
        let asked: String = question()
            .iter()
            .filter_map(|id| pieces.get(usize::try_from(*id).ok()?)?.as_deref())
            .collect();
        if asked != ASKED {
            return Err(format!(
                "it is another model's: the question reads `{asked}`"
            ));
        }
        for piece in &mut pieces {
            if !piece.as_deref().is_some_and(is_plain) {
                *piece = None;
            }
        }
        Ok(Self(pieces))
    }

    /// The likeliest token that may be written next, or that the answer
    /// ends. `scores` has one for each of the model's tokens.
    fn choose(&self, scores: &[f32]) -> Choice<'_> {
        let end = usize::try_from(END).unwrap_or(usize::MAX);
        let best = scores
            .iter()
            .zip(&self.0)
            .enumerate()
            .filter(|(id, (_, piece))| *id == end || piece.is_some())
            .max_by(|(_, (a, _)), (_, (b, _))| a.total_cmp(b));
        match best {
            Some((id, (_, Some(piece)))) => Choice::Token(id as i64, piece),
            _ => Choice::End,
        }
    }
}

/// What the model goes on with.
#[derive(Debug, PartialEq, Eq)]
enum Choice<'a> {
    /// A token, and its spelling.
    Token(i64, &'a str),
    End,
}

/// The sentence as it is written.
#[derive(Default)]
struct Sentence {
    text: String,
    tokens: usize,
}

impl Sentence {
    /// Add a token's spelling. `false` once the sentence is over, or as long
    /// as it may get.
    fn push(&mut self, piece: &str) -> bool {
        self.text.extend(piece.chars().map(|c| match c {
            SPACE => ' ',
            c => c,
        }));
        self.tokens += 1;
        piece != "." && self.tokens < MOST_TOKENS
    }

    /// The sentence with its capital and its full stop, or an ellipsis when
    /// it was cut off. `None` without a word in it.
    fn finish(self) -> Option<String> {
        let words = self.text.trim_matches([' ', ',', '.', '-']);
        let mut rest = words.chars();
        let first = rest.next()?.to_ascii_uppercase();
        let ended = self.text.ends_with('.') || self.tokens < MOST_TOKENS;
        let stop = if ended { '.' } else { '…' };
        Some(format!("{first}{}{stop}", rest.as_str()))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests;
