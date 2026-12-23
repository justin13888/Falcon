//! An in-process S3 endpoint for the storage integration tests.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use falcon_storage::OpendalStorage;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};

type Objects = Arc<Mutex<HashMap<String, Vec<u8>>>>;

/// Serve path-style S3 `PUT`, `GET` (with an optional single `Range`),
/// `HEAD`, `DELETE` and an unpaged `ListObjectsV2` on an ephemeral port,
/// keeping every object in memory. Signatures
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
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let (path, query) = (path.to_string(), query.to_string());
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

        let (status, extra, payload) = respond(&method, &path, &query, &headers, body, &objects);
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
    query: &str,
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
    if method == "DELETE" {
        objects.remove(path);
        return ("204 No Content", vec![], Vec::new());
    }
    if query.contains("list-type=2") {
        return ("200 OK", vec![], list(path, query, &objects));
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

/// Every object under the listing's `prefix`, in one page.
fn list(bucket: &str, query: &str, objects: &HashMap<String, Vec<u8>>) -> Vec<u8> {
    let prefix = url::form_urlencoded::parse(query.as_bytes())
        .find(|(name, _)| name == "prefix")
        .map_or(String::new(), |(_, value)| value.into_owned());
    let bucket = format!("{}/", bucket.trim_end_matches('/'));
    let mut keys: Vec<(&str, usize)> = objects
        .iter()
        .filter_map(|(path, body)| Some((path.strip_prefix(&bucket)?, body.len())))
        .filter(|(key, _)| key.starts_with(&prefix))
        .collect();
    keys.sort_unstable();
    let mut xml = String::from("<ListBucketResult><IsTruncated>false</IsTruncated>");
    for (key, size) in keys {
        xml.push_str(&format!(
            "<Contents><Key>{key}</Key><LastModified>2025-01-01T00:00:00.000Z</LastModified>\
             <ETag>\"fake\"</ETag><Size>{size}</Size></Contents>"
        ));
    }
    xml.push_str("</ListBucketResult>");
    xml.into_bytes()
}

/// An S3 backend over an endpoint of its own.
pub(crate) async fn s3_storage() -> OpendalStorage {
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
