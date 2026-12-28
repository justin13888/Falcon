#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey as Verifier};
use proptest::prelude::*;

use super::*;

/// The browser of the example in RFC 8291, section 5.
fn browser(endpoint: &str) -> Subscription {
    Subscription {
        endpoint: endpoint.into(),
        p256dh: "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4".into(),
        auth: "BTBZMqHH6r4Tts7J_aSIgg".into(),
    }
}

fn private(text: &str) -> PrivateKey {
    let bytes = URL_SAFE_NO_PAD.decode(text).unwrap();
    PrivateKey::from_private_key(&ECDH_P256, &bytes).unwrap()
}

const APPLE: &str = "https://web.push.apple.com/QOabc";

/// What the browser reads out of `body`, by RFC 8291 from its side.
fn read(body: &[u8]) -> Vec<u8> {
    let own = private("q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94");
    let subscription = browser(APPLE);
    let public = URL_SAFE_NO_PAD.decode(subscription.p256dh).unwrap();
    let auth = URL_SAFE_NO_PAD.decode(subscription.auth).unwrap();
    let (salt, theirs) = (&body[..16], &body[21..86]);
    let input: [u8; 32] = agree(
        &own,
        UnparsedPublicKey::new(&ECDH_P256, theirs),
        Unspecified,
        |shared| {
            let secret = Salt::new(HKDF_SHA256, &auth).extract(shared);
            derive(&secret, &[b"WebPush: info\0", &public, theirs])
        },
    )
    .unwrap();
    let secret = Salt::new(HKDF_SHA256, salt).extract(&input);
    let key: [u8; 16] = derive(&secret, &[b"Content-Encoding: aes128gcm\0"]).unwrap();
    let nonce: [u8; 12] = derive(&secret, &[b"Content-Encoding: nonce\0"]).unwrap();
    let mut record = body[86..].to_vec();
    let opened = LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &key).unwrap())
        .open_in_place(
            Nonce::assume_unique_for_key(nonce),
            Aad::empty(),
            &mut record,
        )
        .unwrap();
    assert_eq!(opened.last(), Some(&2), "the last record's delimiter");
    opened[..opened.len() - 1].to_vec()
}

#[test]
fn the_example_of_rfc_8291_comes_out_byte_for_byte() {
    let salt = URL_SAFE_NO_PAD.decode("DGv6ra1nlYgDCS1FRnbzlw").unwrap();
    let body = encrypt_with(
        b"When I grow up, I want to be a watermelon",
        &browser(APPLE),
        &private("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw"),
        &salt.try_into().unwrap(),
    )
    .unwrap();
    assert_eq!(
        URL_SAFE_NO_PAD.encode(body),
        "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27ml\
         mlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPT\
         pK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
    );
}

#[test]
fn no_two_messages_share_a_key_or_a_salt() {
    let send = || encrypt(b"the same", &browser(APPLE)).unwrap();
    let (a, b) = (send(), send());
    assert_ne!(a[..16], b[..16]);
    assert_ne!(a[21..86], b[21..86]);
    assert_eq!(read(&a), b"the same");
}

proptest! {
    #[test]
    fn the_browser_reads_what_was_sent(message in proptest::collection::vec(any::<u8>(), 0..=MAX_PLAINTEXT)) {
        let body = encrypt(&message, &browser(APPLE)).unwrap();
        prop_assert!(body.len() <= 4096, "a push service must take 4096 bytes and no more");
        prop_assert_eq!(read(&body), message);
    }
}

#[test]
fn a_message_too_long_for_a_push_service_is_refused() {
    let long = vec![0; MAX_PLAINTEXT + 1];
    assert!(encrypt(&long, &browser(APPLE)).is_err());
}

#[test]
fn only_the_push_services_of_known_browsers_are_sent_to() {
    for endpoint in [
        APPLE,
        "https://fcm.googleapis.com/fcm/send/abc",
        "https://updates.push.services.mozilla.com/wpush/v2/abc",
        "https://wns2-par02p.notify.windows.com/w/?token=abc",
        "https://web.push.apple.com:443/abc",
    ] {
        assert_eq!(browser(endpoint).check(), Ok(()), "{endpoint}");
    }
    for endpoint in [
        "http://web.push.apple.com/abc",
        "https://web.push.apple.com:8443/abc",
        "https://me@web.push.apple.com/abc",
        "https://web.push.apple.com@10.0.0.5/abc",
        "https://web.push.apple.com.example.com/abc",
        "https://evilpush.apple.com/abc",
        "https://notfcm.googleapis.com/abc",
        "https://storage.googleapis.com/abc",
        "https://10.0.0.5/abc",
        "https://[::1]/abc",
        "https://localhost/abc",
        "web.push.apple.com/abc",
        "",
    ] {
        assert_eq!(
            browser(endpoint).check(),
            Err(SubscriptionError::Endpoint),
            "{endpoint}"
        );
    }
}

#[test]
fn keys_that_cannot_be_encrypted_to_are_refused() {
    let good = browser(APPLE);
    let off_the_curve = URL_SAFE_NO_PAD.encode([4; 65]);
    for (p256dh, auth) in [
        ("", good.auth.as_str()),
        ("not base64!", &good.auth),
        (&good.auth, &good.auth),
        (&off_the_curve, &good.auth),
        (&good.p256dh, ""),
        (&good.p256dh, &good.p256dh),
    ] {
        let bad = Subscription {
            p256dh: p256dh.into(),
            auth: auth.into(),
            ..good.clone()
        };
        assert_eq!(bad.check(), Err(SubscriptionError::Keys), "{p256dh}/{auth}");
    }
    // Some browsers' libraries pad base64url.
    let padded = Subscription {
        auth: format!("{}==", good.auth),
        ..good
    };
    assert_eq!(padded.check(), Ok(()));
}

#[test]
fn a_request_is_signed_for_the_service_it_goes_to() {
    let key = ServerKey::from_pkcs8(&ServerKey::generate().unwrap()).unwrap();
    let now: Timestamp = "2026-12-27T12:00:00Z".parse().unwrap();
    let header = key.authorization(APPLE, now).unwrap();
    let (token, public) = header
        .strip_prefix("vapid t=")
        .unwrap()
        .split_once(", k=")
        .unwrap();
    assert_eq!(public, key.public());
    assert!(!header.contains("QOabc"), "the endpoint itself is not sent");

    let (signed, signature) = token.rsplit_once('.').unwrap();
    let decode = |text: &str| URL_SAFE_NO_PAD.decode(text).unwrap();
    Verifier::new(&ECDSA_P256_SHA256_FIXED, decode(public))
        .verify(signed.as_bytes(), &decode(signature))
        .unwrap();
    let (head, claims) = signed.split_once('.').unwrap();
    let json = |text| serde_json::from_slice::<serde_json::Value>(&decode(text)).unwrap();
    assert_eq!(json(head)["alg"], "ES256");
    let claims = json(claims);
    assert_eq!(claims["aud"], "https://web.push.apple.com");
    let left = claims["exp"].as_i64().unwrap() - now.as_second();
    assert!(left > 0 && left <= 24 * 3600, "{left}");
    assert!(claims["sub"].as_str().unwrap().starts_with("https://"));

    assert!(key.authorization("https://10.0.0.5/", now).is_err());
}

#[test]
fn a_stored_key_opens_as_the_same_one_and_nothing_else_does() {
    let stored = ServerKey::generate().unwrap();
    let public = |bytes: &[u8]| ServerKey::from_pkcs8(bytes).unwrap().public();
    assert_eq!(public(&stored), public(&stored));
    assert_ne!(public(&stored), public(&ServerKey::generate().unwrap()));
    assert!(ServerKey::from_pkcs8(b"nonsense").is_err());
}

#[test]
fn nothing_secret_is_printed() {
    let shown = format!("{:?}", browser(APPLE));
    assert!(
        !shown.contains("QOabc") && !shown.contains("BTBZ"),
        "{shown}"
    );
}
