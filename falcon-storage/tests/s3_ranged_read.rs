//! The S3 backend's ranged read against an in-process S3 endpoint that
//! answers ranges the way S3 does (RFC 9110 §14): a range inside the object
//! is `206` with exactly its bytes, a range that overhangs the end is `206`
//! with the bytes that exist (a short read), and a range starting at or past
//! the end is `416`. Both of the last two must surface as
//! [`StorageError::RangeOutOfBounds`] carrying the object's size, never as
//! short data a chunk reader would hand on as a fragment.

#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use falcon_storage::{ContentType, OpendalStorage, Storage, StorageError, StorageKey};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};

type Objects = Arc<Mutex<HashMap<String, Vec<u8>>>>;

/// Serve path-style S3 `PUT`, `GET` (with an optional single `Range`) and
/// `HEAD` on an ephemeral port, keeping every object in memory. Signatures
/// are not checked. Returns the endpoint URL.
async fn fake_s3() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let objects = Objects::default();
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            tokio::spawn(serve(socket, objects.clone()));
        }
    });
    format!("http://{addr}")
}

async fn serve(socket: TcpStream, objects: Objects) {
    let mut reader = BufReader::new(socket);
    loop {
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).await.unwrap_or(0) == 0 {
            return;
        }
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let target = parts.next().unwrap_or_default();
        let path = target.split('?').next().unwrap_or_default().to_string();
        let mut headers = HashMap::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
            }
        }
        let length: usize = headers
            .get("content-length")
            .map_or(0, |v| v.parse().unwrap());
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body).await.unwrap();

        let (status, extra, payload) = respond(&method, &path, &headers, body, &objects);
        let mut response = format!("HTTP/1.1 {status}\r\n");
        for (name, value) in extra {
            response.push_str(&format!("{name}: {value}\r\n"));
        }
        let advertised = if method == "HEAD" {
            objects.lock().unwrap().get(&path).map_or(0, Vec::len)
        } else {
            payload.len()
        };
        response.push_str(&format!("content-length: {advertised}\r\n\r\n"));
        let socket = reader.get_mut();
        socket.write_all(response.as_bytes()).await.unwrap();
        if method != "HEAD" {
            socket.write_all(&payload).await.unwrap();
        }
    }
}

fn respond(
    method: &str,
    path: &str,
    headers: &HashMap<String, String>,
    body: Vec<u8>,
    objects: &Objects,
) -> (&'static str, Vec<(&'static str, String)>, Vec<u8>) {
    let etag = ("etag", "\"fake\"".to_string());
    let modified = ("last-modified", "Wed, 01 Jan 2025 00:00:00 GMT".to_string());
    let mut objects = objects.lock().unwrap();
    if method == "PUT" {
        objects.insert(path.to_string(), body);
        return ("200 OK", vec![etag], Vec::new());
    }
    let Some(object) = objects.get(path) else {
        let error = b"<Error><Code>NoSuchKey</Code></Error>".to_vec();
        return ("404 Not Found", vec![], error);
    };
    let size = object.len();
    let Some(range) = headers.get("range") else {
        return ("200 OK", vec![etag, modified], object.clone());
    };
    let (start, end) = range
        .strip_prefix("bytes=")
        .and_then(|r| r.split_once('-'))
        .unwrap();
    let start: usize = start.parse().unwrap();
    let end: usize = if end.is_empty() {
        size.saturating_sub(1)
    } else {
        end.parse().unwrap()
    };
    if start >= size {
        let error = b"<Error><Code>InvalidRange</Code></Error>".to_vec();
        return (
            "416 Range Not Satisfiable",
            vec![("content-range", format!("bytes */{size}"))],
            error,
        );
    }
    // An overhanging end is clamped to the object, as S3 does.
    let last = end.min(size - 1);
    (
        "206 Partial Content",
        vec![
            etag,
            modified,
            ("content-range", format!("bytes {start}-{last}/{size}")),
        ],
        object[start..=last].to_vec(),
    )
}

async fn storage() -> OpendalStorage {
    let endpoint = fake_s3().await;
    OpendalStorage::s3(
        "bucket",
        "us-east-1",
        "/",
        Some(&endpoint),
        Some("test-access-key"),
        Some("test-secret-key"),
    )
    .unwrap()
}

/// A range inside the object reads exactly its bytes over S3.
#[tokio::test]
async fn an_inner_range_reads_exactly_its_bytes() {
    let s3 = storage().await;
    let key = StorageKey::new("cameras/c/chunk-0.chunk").unwrap();
    s3.put(
        &key,
        Bytes::from_static(b"hello"),
        ContentType::octet_stream(),
    )
    .await
    .unwrap();
    assert_eq!(&s3.get_range(&key, 1, 3).await.unwrap()[..], b"ell");
    assert_eq!(&s3.get_range(&key, 0, 5).await.unwrap()[..], b"hello");
    assert_eq!(&s3.get_range(&key, 4, 1).await.unwrap()[..], b"o");
}

/// A range that overhangs the end, which S3 answers with the bytes that
/// exist, and one starting past the end, which S3 refuses with `416`, are
/// both `RangeOutOfBounds` with the object's size.
#[tokio::test]
async fn an_overhanging_range_is_out_of_bounds() {
    let s3 = storage().await;
    let key = StorageKey::new("cameras/c/chunk-1.chunk").unwrap();
    s3.put(
        &key,
        Bytes::from_static(b"hello"),
        ContentType::octet_stream(),
    )
    .await
    .unwrap();
    for (offset, len) in [(3, 3), (0, 6), (5, 1), (9, 1)] {
        let err = s3.get_range(&key, offset, len).await.unwrap_err();
        assert!(
            matches!(err, StorageError::RangeOutOfBounds { size: 5, .. }),
            "{offset}+{len}: {err:?}"
        );
    }
}

/// A sealed chunk uploaded from its spool file in one part reads back by
/// range. Multipart uploads (a file over one 8 MiB part) are not served by
/// this endpoint.
#[tokio::test]
async fn a_chunk_uploaded_from_a_file_reads_back_by_range() {
    let s3 = storage().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("spooled.chunk");
    std::fs::write(&path, b"fragment-afragment-b").unwrap();
    let key = StorageKey::new("cameras/c/chunk-2.chunk").unwrap();
    let size = s3
        .put_file(&key, &path, ContentType::octet_stream())
        .await
        .unwrap();
    assert_eq!(size, 20);
    assert_eq!(
        &s3.get_range(&key, 10, 10).await.unwrap()[..],
        b"fragment-b"
    );
}

/// A ranged read of a missing object is `NotFound`.
#[tokio::test]
async fn a_missing_object_is_not_found() {
    let s3 = storage().await;
    let key = StorageKey::new("cameras/c/absent.chunk").unwrap();
    let err = s3.get_range(&key, 0, 1).await.unwrap_err();
    assert!(matches!(err, StorageError::NotFound { .. }), "{err:?}");
}
