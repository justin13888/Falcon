//! SmolVLM-256M via `ort` (adr/0083), as three ONNX models:
//!
//! Picture:    `pixel_values`, `(1, 1, 3, 512, 512)` f32, and
//!             `pixel_attention_mask`, `(1, 1, 512, 512)` bool
//!             → `image_features`, `(1, 64, W)` f32
//! Embeddings: `input_ids`, `(1, L)` i64 → `inputs_embeds`, `(1, L, W)` f32
//! Decoder:    `inputs_embeds`, `attention_mask`, `position_ids` and, for
//!             each layer, the `past_key_values` of the tokens before
//!             → `logits`, `(1, L, 49280)` f32, and each layer's `present`

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use falcon_core::ExecutionProvider;
use ndarray::{Array2, Array4};
use ort::session::{Session, SessionInputValue};
use ort::value::{DynValue, Tensor, TensorRef, ValueType};
use parking_lot::Mutex;

use super::{
    CHOICES, Choice, Describer, PICTURE, PICTURE_TOKENS, SIDE, Sentence, Vocabulary, picture_input,
    question,
};
use crate::error::CvError;
use crate::model_store::ModelHandle;
use crate::ort_runtime::{SessionTuning, tuned_session};

/// All three models, one picture at a time on one CPU thread.
pub struct OrtSmolVlm(Arc<Mutex<Models>>);

struct Models {
    picture: Session,
    embeddings: Session,
    decoder: Session,
    /// The decoder's inputs of what came before, and the outputs that are
    /// the next step's.
    past: Vec<Past>,
    /// Numbers a token is embedded as.
    width: usize,
    vocabulary: Vocabulary,
}

struct Past {
    input: String,
    output: String,
    heads: usize,
    size: usize,
}

impl std::fmt::Debug for OrtSmolVlm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrtSmolVlm").finish_non_exhaustive()
    }
}

fn failed(why: impl std::fmt::Display) -> CvError {
    CvError::Scheduler(format!("SmolVLM: {why}"))
}

/// The shape of a tensor type; -1 is a dimension of any size.
fn shape(kind: &ValueType) -> Option<&[i64]> {
    match kind {
        ValueType::Tensor { shape, .. } => Some(shape),
        _ => None,
    }
}

/// Refuse a session without one of `inputs` or without `output`, naming the
/// file.
fn expect(session: &Session, path: &Path, inputs: &[&str], output: &str) -> Result<(), CvError> {
    let missing = inputs
        .iter()
        .find(|name| !session.inputs().iter().any(|i| i.name() == **name))
        .or_else(|| {
            let found = session.outputs().iter().any(|o| o.name() == output);
            (!found).then_some(&output)
        });
    missing.map_or(Ok(()), |name| {
        Err(failed(format!("{} has no `{name}`", path.display())))
    })
}

impl OrtSmolVlm {
    /// Load the models on the CPU provider with one thread each, whatever
    /// the object detector runs on: the time a picture takes is then what it
    /// costs, which is what paces the descriptions.
    ///
    /// # Errors
    ///
    /// [`CvError::Scheduler`] when a file is not what is described above,
    /// [`CvError::Io`] when the vocabulary cannot be read, and any ONNX
    /// Runtime error building a session.
    pub fn load(
        picture: &ModelHandle,
        embeddings: &ModelHandle,
        decoder: &ModelHandle,
        vocabulary: &ModelHandle,
    ) -> Result<Self, CvError> {
        let words = Vocabulary::parse(&std::fs::read_to_string(&vocabulary.path)?)
            .map_err(|e| failed(format!("{}: {e}", vocabulary.path.display())))?;
        let tuning = SessionTuning {
            provider: ExecutionProvider::Cpu,
            intra_threads: 1,
            ..SessionTuning::default()
        };
        let open = |file: &ModelHandle, inputs: &[&str], output: &str| {
            let (session, _) = tuned_session(&file.path, &tuning)?;
            expect(&session, &file.path, inputs, output)?;
            Ok::<_, CvError>(session)
        };
        let picture = open(
            picture,
            &["pixel_values", "pixel_attention_mask"],
            "image_features",
        )?;
        let embeddings_session = open(embeddings, &["input_ids"], "inputs_embeds")?;
        let decoder_session = open(
            decoder,
            &["inputs_embeds", "attention_mask", "position_ids"],
            "logits",
        )?;
        let width = embeddings_session
            .outputs()
            .first()
            .and_then(|o| usize::try_from(*shape(o.dtype())?.last()?).ok())
            .ok_or_else(|| failed("the embeddings have no fixed width"))?;
        let past = decoder_session
            .inputs()
            .iter()
            .filter_map(|input| {
                let layer = input.name().strip_prefix("past_key_values.")?;
                let [_, heads, _, size] = shape(input.dtype())? else {
                    return None;
                };
                Some(Past {
                    input: input.name().to_owned(),
                    output: format!("present.{layer}"),
                    heads: usize::try_from(*heads).ok()?,
                    size: usize::try_from(*size).ok()?,
                })
            })
            .collect();
        Ok(Self(Arc::new(Mutex::new(Models {
            picture,
            embeddings: embeddings_session,
            decoder: decoder_session,
            past,
            width,
            vocabulary: words,
        }))))
    }
}

impl Models {
    /// Each of `tokens` as the decoder reads it, one after another.
    fn embed(&mut self, tokens: Vec<i64>) -> Result<Vec<f32>, CvError> {
        let input = Tensor::from_array(([1, tokens.len()], tokens))?;
        let outputs = self.embeddings.run(ort::inputs!["input_ids" => input])?;
        let (_, values) = outputs
            .get("inputs_embeds")
            .ok_or_else(|| failed("no embeddings"))?
            .try_extract_tensor::<f32>()?;
        Ok(values.to_vec())
    }

    /// The question, with what the picture shows in the picture's place.
    fn ask(&mut self, image: &image::RgbImage) -> Result<Vec<f32>, CvError> {
        let tokens = question();
        let mut asked = self.embed(tokens.clone())?;
        let pixels = picture_input(image);
        let side = SIDE as usize;
        let mask = Array4::from_elem((1, 1, side, side), true);
        let outputs = self.picture.run(ort::inputs![
            "pixel_values" => TensorRef::from_array_view(pixels.view())?,
            "pixel_attention_mask" => TensorRef::from_array_view(mask.view())?,
        ])?;
        let (_, features) = outputs
            .get("image_features")
            .ok_or_else(|| failed("no image features"))?
            .try_extract_tensor::<f32>()?;
        if features.len() != PICTURE_TOKENS * self.width {
            return Err(failed(format!("{} numbers for a picture", features.len())));
        }
        let places = asked
            .chunks_exact_mut(self.width)
            .zip(&tokens)
            .filter(|(_, token)| **token == PICTURE);
        for ((place, _), seen) in places.zip(features.chunks_exact(self.width)) {
            place.copy_from_slice(seen);
        }
        Ok(asked)
    }

    /// Write the answer a token at a time, always the likeliest.
    fn answer(&mut self, asked: Vec<f32>) -> Result<Option<String>, CvError> {
        let mut past = self
            .past
            .iter()
            .map(|p| {
                let none = Array4::<f32>::zeros((1, p.heads, 0, p.size));
                Ok(Tensor::from_array(none)?.into_dyn())
            })
            .collect::<Result<Vec<DynValue>, CvError>>()?;
        let mut sentence = Sentence::default();
        let mut embedded = asked;
        let mut read = 0;
        loop {
            let new = embedded.len() / self.width;
            let positions: Vec<i64> = (read..read + new).map(|p| p as i64).collect();
            read += new;
            let mut inputs: Vec<(&str, SessionInputValue<'_>)> = vec![
                (
                    "inputs_embeds",
                    Tensor::from_array(([1, new, self.width], embedded))?.into(),
                ),
                (
                    "attention_mask",
                    Tensor::from_array(Array2::<i64>::ones((1, read)))?.into(),
                ),
                (
                    "position_ids",
                    Tensor::from_array(([1, new], positions))?.into(),
                ),
            ];
            for (p, value) in self.past.iter().zip(past.drain(..)) {
                inputs.push((&p.input, value.into()));
            }
            let mut outputs = self.decoder.run(inputs)?;
            for p in &self.past {
                past.push(
                    outputs
                        .remove(&p.output)
                        .ok_or_else(|| failed(format!("no `{}`", p.output)))?,
                );
            }
            let logits = outputs.get("logits").ok_or_else(|| failed("no logits"))?;
            let (_, scores) = logits.try_extract_tensor::<f32>()?;
            let last = scores
                .rchunks_exact(CHOICES)
                .next()
                .ok_or_else(|| failed("too few logits"))?;
            let Choice::Token(token, piece) = self.vocabulary.choose(last) else {
                break;
            };
            if !sentence.push(piece) {
                break;
            }
            drop(outputs);
            embedded = self.embed(vec![token])?;
        }
        Ok(sentence.finish())
    }
}

#[async_trait]
impl Describer for OrtSmolVlm {
    async fn describe(&self, file: Bytes) -> Result<Option<String>, CvError> {
        let models = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || {
            let image = image::load_from_memory(&file)?.into_rgb8();
            let mut models = models.lock();
            let asked = models.ask(&image)?;
            models.answer(asked)
        })
        .await
        .map_err(failed)?
    }
}
