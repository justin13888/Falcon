use proptest::prelude::*;
use serde_json::{Value, json};

use super::*;

/// The reference: see `describe_reference.py` beside it.
fn reference() -> Value {
    serde_json::from_str(include_str!("../../tests/fixtures/describe_reference.json")).unwrap()
}

/// The part of the real vocabulary the question uses, and `more`.
fn vocabulary(more: &[(&str, usize)]) -> String {
    let mut pieces = reference()["pieces"].as_object().unwrap().clone();
    for (piece, id) in more {
        pieces.insert((*piece).to_owned(), json!(id));
    }
    Value::Object(pieces).to_string()
}

fn scores(best: &[(usize, f32)]) -> Vec<f32> {
    let mut scores = vec![0.0; CHOICES];
    for (id, score) in best {
        scores[*id] = *score;
    }
    scores
}

/// The question is what the model's own tokenizer makes of it.
#[test]
fn the_question_is_the_references() {
    let tokens: Vec<i64> = serde_json::from_value(reference()["question"].clone()).unwrap();
    assert_eq!(question(), tokens);
}

/// Another model's vocabulary is refused rather than read as nonsense.
#[test]
fn only_this_models_vocabulary_is_read() {
    assert!(Vocabulary::parse(&vocabulary(&[])).is_ok());
    let another = vocabulary(&[]).replace("Describe", "Paint");
    for (json, why) in [
        (another.as_str(), "another model's"),
        ("{}", "another model's"),
        (r#"{"a": 49280}"#, "token 49280"),
        ("#version: 0.2", "expected"),
    ] {
        let error = Vocabulary::parse(json).err().unwrap();
        assert!(error.contains(why), "{error}");
    }
}

/// adr/0083: names, plates and what a sign says cannot be spelled.
#[test]
fn only_plain_words_may_be_written() {
    for piece in ["Ġperson", "ing", "Ġa", ",", ".", "-", "'s"] {
        assert!(is_plain(piece), "{piece}");
    }
    for piece in [
        "ĠJohn",
        "John",
        "mcDonald",
        "Ġ7",
        "42",
        "\"",
        "Ġ'",
        "'",
        "--",
        "Ġ",
        "ĠĠ",
        "",
        "Ċ",
        "é",
        "<|im_start|>",
        "aĠb",
        "(",
    ] {
        assert!(!is_plain(piece), "{piece}");
    }
}

/// The likeliest of the tokens allowed is chosen, however likely another is.
#[test]
fn the_likeliest_plain_token_is_chosen() {
    let words = [("Ġman", 1000), ("Ġdog", 1001), ("ĠJohn", 1002)];
    let vocabulary = Vocabulary::parse(&vocabulary(&words)).unwrap();
    let end = usize::try_from(END).unwrap();
    let john = scores(&[(1002, 9.0), (1000, 5.0), (1001, 4.0), (end, 3.0)]);
    assert_eq!(vocabulary.choose(&john), Choice::Token(1000, "Ġman"));
    let over = scores(&[(1002, 9.0), (1000, 5.0), (end, 6.0)]);
    assert_eq!(vocabulary.choose(&over), Choice::End);
}

fn written(pieces: &[&str]) -> Option<String> {
    let mut sentence = Sentence::default();
    for piece in pieces {
        if !sentence.push(piece) {
            break;
        }
    }
    sentence.finish()
}

#[test]
fn an_answer_is_one_sentence() {
    let dog = ["Ġa", "Ġdog", "Ġon", "Ġa", "Ġboat", ".", "Ġit", "Ġis"];
    assert_eq!(written(&dog).unwrap(), "A dog on a boat.");
    assert_eq!(written(&dog[..2]).unwrap(), "A dog.");
    assert_eq!(written(&["Ġtwo", "Ġcars", ","]).unwrap(), "Two cars.");
    assert_eq!(written(&[]), None);
    assert_eq!(written(&["-", "."]), None);
    let endless = written(&["Ġdog"; 100]).unwrap();
    assert_eq!(endless.matches("og").count(), MOST_TOKENS);
    assert!(endless.starts_with("Dog dog") && endless.ends_with("dog…"));
}

proptest! {
    /// Whatever the model would rather say, no capital but the first, no
    /// digit and no quote is ever in a description.
    #[test]
    fn a_description_is_plain(ranked in prop::collection::vec(any::<[i8; 5]>(), 1..60)) {
        let words = [("Ġman", 1000), ("ĠJohn", 1001), ("7", 1002), ("s", 1003), ("\"", 1004)];
        let vocabulary = Vocabulary::parse(&vocabulary(&words)).unwrap();
        let mut sentence = Sentence::default();
        for row in ranked {
            let best: Vec<(usize, f32)> = (1000..).zip(row.map(f32::from)).collect();
            let Choice::Token(_, piece) = vocabulary.choose(&scores(&best)) else { break };
            if !sentence.push(piece) { break }
        }
        if let Some(said) = sentence.finish() {
            let mut chars = said.chars();
            prop_assert!(chars.next().unwrap().is_ascii_uppercase());
            let plain = |c: char| c.is_ascii_lowercase() || " ,.-'…".contains(c);
            prop_assert!(chars.all(plain), "{}", said);
        }
    }
}

proptest! {
    // Each case scales a picture up to the model's size.
    #![proptest_config(ProptestConfig::with_cases(16))]

    /// Every picture fills the model's input, from -1 to 1, corner to corner.
    #[test]
    fn a_picture_fills_the_input(width in 1_u32..400, height in 1_u32..400, value: [u8; 3]) {
        let input = picture_input(&RgbImage::from_pixel(width, height, image::Rgb(value)));
        prop_assert_eq!(input.shape(), [1, 1, 3, 512, 512]);
        for (channel, value) in value.iter().enumerate() {
            let expected = f32::from(*value) / 127.5 - 1.0;
            for (y, x) in [(0, 0), (0, 511), (511, 0), (511, 511), (256, 256)] {
                prop_assert!((input[(0, 0, channel, y, x)] - expected).abs() < 0.01);
            }
        }
    }
}
