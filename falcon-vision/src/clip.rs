//! What CLIP reads (adr/0081): pictures as a tensor and text as tokens, the
//! way the model was trained on them.
//!
//! The tokenizer is CLIP's own byte-pair encoding. Its vocabulary is a list
//! of merges, best first, over an alphabet of 256 bytes, each of which also
//! has a form that ends a word. A token's id is its place in that order.

use std::collections::HashMap;

use async_trait::async_trait;
use bytes::Bytes;
use image::{Rgb, RgbImage, imageops};
use ndarray::Array4;

use crate::error::CvError;

/// Embeds pictures and text into one space, where a picture lies near the
/// text that describes it.
#[async_trait]
pub trait ClipEmbedder: Send + Sync + 'static {
    /// The unit-length embedding of a JPEG or PNG file.
    ///
    /// # Errors
    ///
    /// [`CvError::Image`] when the file does not decode, and any other error
    /// when the model fails.
    async fn embed_image(&self, file: Bytes) -> Result<Vec<f32>, CvError>;
    /// The unit-length embedding of an English text.
    ///
    /// # Errors
    ///
    /// When the model fails.
    async fn embed_text(&self, text: &str) -> Result<Vec<f32>, CvError>;
    /// Names the model pictures are embedded by. Embeddings of different
    /// models cannot be compared.
    fn model_id(&self) -> &str;
}

/// Side of the square picture the model sees.
const SIDE: u32 = 224;
/// Mean and standard deviation of the pictures CLIP was trained on, by
/// channel, of values from 0 to 1.
const MEAN: [f32; 3] = [0.481_454_66, 0.457_827_5, 0.408_210_73];
const STD: [f32; 3] = [0.268_629_54, 0.261_302_6, 0.275_777_1];
/// [`MEAN`] as a colour.
const MEAN_COLOUR: Rgb<u8> = Rgb([123, 117, 104]);

/// `image` as the model's input, `(1, 3, 224, 224)`. One that is not square
/// is padded with the mean colour, so nothing is cut off.
pub(crate) fn image_input(image: &RgbImage) -> Array4<f32> {
    let (width, height) = image.dimensions();
    let side = width.max(height).max(1);
    let mut square = RgbImage::from_pixel(side, side, MEAN_COLOUR);
    imageops::replace(
        &mut square,
        image,
        i64::from((side - width) / 2),
        i64::from((side - height) / 2),
    );
    let scaled = imageops::resize(&square, SIDE, SIDE, imageops::FilterType::CatmullRom);
    let mut input = Array4::zeros((1, 3, SIDE as usize, SIDE as usize));
    for (x, y, pixel) in scaled.enumerate_pixels() {
        for (channel, ((value, mean), std)) in pixel.0.iter().zip(MEAN).zip(STD).enumerate() {
            if let Some(cell) = input.get_mut((0, channel, y as usize, x as usize)) {
                *cell = (f32::from(*value) / 255.0 - mean) / std;
            }
        }
    }
    input
}

/// The most tokens the model reads, with the two that mark start and end.
const MAX_TOKENS: usize = 77;
const BYTES: u32 = 256;

/// Splits text into CLIP's tokens.
pub(crate) struct ClipTokenizer {
    /// Ids of the 256 bytes inside a word; one that ends it is 256 higher.
    bytes: [u32; 256],
    /// What a pair of tokens merges into. The lowest id merges first.
    merges: HashMap<(u32, u32), u32>,
}

impl std::fmt::Debug for ClipTokenizer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClipTokenizer")
            .field("merges", &self.merges.len())
            .finish_non_exhaustive()
    }
}

/// The 256 bytes in the vocabulary's order, each with the character that
/// stands for it there: itself where that is printable, else one from
/// U+0100 on.
fn alphabet() -> impl Iterator<Item = (u8, char)> {
    let printable = |b: &u8| matches!(b, b'!'..=b'~' | 0xA1..=0xAC | 0xAE..=0xFF);
    let shown = (0..=u8::MAX).filter(printable).map(|b| (b, char::from(b)));
    let hidden = (0..=u8::MAX).filter(move |b| !printable(b));
    shown.chain(hidden.zip('\u{100}'..))
}

/// What a merge's right side ends with when it ends a word.
const WORD_END: &str = "</w>";

impl ClipTokenizer {
    /// Read a vocabulary: a header line, then a merge a line, its two sides
    /// apart by a space.
    ///
    /// # Errors
    ///
    /// The first line that is not a merge of tokens known by then.
    pub(crate) fn parse(vocabulary: &str) -> Result<Self, String> {
        let mut bytes = [0; 256];
        let mut ids: HashMap<String, u32> = HashMap::new();
        for ((byte, shown), id) in alphabet().zip(0..) {
            if let Some(slot) = bytes.get_mut(usize::from(byte)) {
                *slot = id;
            }
            ids.insert(shown.to_string(), id);
            ids.insert(format!("{shown}{WORD_END}"), id + BYTES);
        }
        let mut merges = HashMap::new();
        let lines = vocabulary.lines().skip(1).filter(|line| !line.is_empty());
        for (line, id) in lines.zip(2 * BYTES..) {
            let sides = line
                .split_once(' ')
                .and_then(|(l, r)| Some(((*ids.get(l)?, *ids.get(r)?), format!("{l}{r}"))));
            let Some((pair, joined)) = sides else {
                return Err(format!("`{line}` merges no two tokens before it"));
            };
            merges.insert(pair, id);
            ids.insert(joined, id);
        }
        Ok(Self { bytes, merges })
    }

    /// How many tokens the vocabulary has.
    pub(crate) fn len(&self) -> usize {
        2 * BYTES as usize + self.merges.len() + 2
    }

    /// The model's input for `text`: its tokens between the start and the
    /// end marker, the last two of the vocabulary. What does not fit is cut
    /// off.
    pub(crate) fn encode(&self, text: &str) -> Vec<i64> {
        let end = self.len() as i64 - 1;
        let mut tokens = vec![end - 1];
        for word in words(&text.to_lowercase()) {
            tokens.extend(self.merge(word).into_iter().map(i64::from));
            if tokens.len() >= MAX_TOKENS {
                break;
            }
        }
        tokens.truncate(MAX_TOKENS - 1);
        tokens.push(end);
        tokens
    }

    /// Merge `word` from its bytes up, the best pair first, everywhere it
    /// occurs, until no pair merges.
    fn merge(&self, word: &str) -> Vec<u32> {
        let mut tokens: Vec<u32> = word
            .bytes()
            .filter_map(|b| self.bytes.get(usize::from(b)).copied())
            .collect();
        if let Some(last) = tokens.last_mut() {
            *last += BYTES;
        }
        loop {
            let best = tokens
                .iter()
                .zip(tokens.iter().skip(1))
                .filter_map(|(l, r)| Some((*self.merges.get(&(*l, *r))?, (*l, *r))))
                .min();
            let Some((id, pair)) = best else {
                return tokens;
            };
            let mut merged = Vec::with_capacity(tokens.len());
            let mut rest = tokens.into_iter().peekable();
            while let Some(token) = rest.next() {
                if token == pair.0 && rest.next_if_eq(&pair.1).is_some() {
                    merged.push(id);
                } else {
                    merged.push(token);
                }
            }
            tokens = merged;
        }
    }
}

/// English endings that are words of their own.
const ENDINGS: [&str; 7] = ["'s", "'t", "'re", "'ve", "'m", "'ll", "'d"];

/// Cut lowercase text into what is merged by itself: an ending, a run of
/// letters, one digit, or a run of anything else but white space.
fn words(text: &str) -> impl Iterator<Item = &str> {
    let other = |c: char| !(c.is_whitespace() || c.is_numeric() || c.is_alphabetic());
    let mut rest = text.trim_start();
    std::iter::from_fn(move || {
        let first = rest.chars().next()?;
        let run = |part: &dyn Fn(char) -> bool| rest.find(|c| !part(c)).unwrap_or(rest.len());
        let length = if let Some(ending) = ENDINGS.iter().find(|e| rest.starts_with(**e)) {
            ending.len()
        } else if first.is_numeric() {
            first.len_utf8()
        } else if first.is_alphabetic() {
            run(&|c| c.is_alphabetic() && !c.is_numeric())
        } else {
            run(&other)
        };
        let (word, after) = rest.split_at_checked(length)?;
        rest = after.trim_start();
        Some(word)
    })
}

/// `embedding` at length 1, so that a dot product is the cosine similarity.
pub(crate) fn unit(mut embedding: Vec<f32>) -> Vec<f32> {
    let length = embedding.iter().map(|v| v * v).sum::<f32>().sqrt();
    if length > 0.0 {
        embedding.iter_mut().for_each(|v| *v /= length);
    }
    embedding
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests;
