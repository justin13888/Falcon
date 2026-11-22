//! Minimal hand-rolled SOAP 1.2 plumbing (stream/onvif.md D1, philosophy.md
//! T2): request envelopes are string templates with escaped interpolations,
//! responses are parsed with quick-xml into a small local-name tree. There is
//! no WSDL codegen and no XML data-binding layer — the handful of ONVIF
//! operations Falcon speaks does not justify one.
//!
//! Response parsing is **namespace-prefix-agnostic**: elements are matched by
//! local name only (stream/onvif.md D2). Cameras disagree wildly about
//! prefixes (`s:`/`env:`/`SOAP-ENV:`, `tds:`/`ns1:` …), and the ONVIF
//! response vocabulary has no local-name collisions that matter to the
//! fields Falcon reads.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::{BytesRef, Event};
use quick_xml::{Reader, XmlVersion};
use sha1::{Digest, Sha1};

use super::error::OnvifError;

/// Maximum element nesting depth accepted from a device. ONVIF responses are
/// ~6 levels deep; 64 is generous headroom while still bounding a hostile
/// "billion laughs by nesting" document.
const MAX_DEPTH: usize = 64;

/// Maximum number of elements accepted from a device — bounds parser memory
/// against a hostile response (the HTTP layer separately caps body bytes).
const MAX_NODES: usize = 100_000;

// ---------------------------------------------------------------------------
// Envelope construction
// ---------------------------------------------------------------------------

/// Escape a text value for interpolation into an envelope template (element
/// content or a double-quoted attribute value).
pub(crate) fn xml_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Format a `Duration` as an `xs:duration` (`PT2S`, `PT0.500S`). Shared by
/// the PTZ deadman timeout and the Events subscription/long-poll budgets.
pub(crate) fn xsd_duration(d: std::time::Duration) -> String {
    let ms = d.as_millis();
    if ms.is_multiple_of(1000) {
        format!("PT{}S", ms / 1000)
    } else {
        format!("PT{}.{:03}S", ms / 1000, ms % 1000)
    }
}

/// Wrap a body (and optional header content) in a SOAP 1.2 envelope.
pub(crate) fn envelope(header: Option<&str>, body: &str) -> String {
    let header = header
        .map(|h| format!("<s:Header>{h}</s:Header>"))
        .unwrap_or_default();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\">\
         {header}<s:Body>{body}</s:Body></s:Envelope>"
    )
}

/// The WS-UsernameToken digest pinned by the ONVIF core spec:
/// `PasswordDigest = Base64(SHA1(nonce-bytes || created || password))`,
/// where `nonce-bytes` are the *raw* nonce (what the header carries
/// base64-encoded) and `created` is the UTC timestamp string sent in
/// `wsu:Created`.
pub(crate) fn password_digest(nonce: &[u8], created: &str, password: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(nonce);
    hasher.update(created.as_bytes());
    hasher.update(password.as_bytes());
    BASE64.encode(hasher.finalize())
}

/// Render the `wsse:Security` header for one request. `nonce` is the raw
/// nonce (16 random bytes in production), `created` an RFC 3339 UTC
/// timestamp.
pub(crate) fn username_token_header(
    username: &str,
    password: &str,
    nonce: &[u8],
    created: &str,
) -> String {
    let digest = password_digest(nonce, created, password);
    let nonce_b64 = BASE64.encode(nonce);
    let username = xml_escape(username);
    format!(
        "<wsse:Security s:mustUnderstand=\"1\" \
         xmlns:wsse=\"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd\" \
         xmlns:wsu=\"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd\">\
         <wsse:UsernameToken>\
         <wsse:Username>{username}</wsse:Username>\
         <wsse:Password Type=\"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordDigest\">{digest}</wsse:Password>\
         <wsse:Nonce EncodingType=\"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-soap-message-security-1.0#Base64Binary\">{nonce_b64}</wsse:Nonce>\
         <wsu:Created>{created}</wsu:Created>\
         </wsse:UsernameToken></wsse:Security>"
    )
}

// ---------------------------------------------------------------------------
// Response parsing
// ---------------------------------------------------------------------------

/// One parsed element: local name, attributes (keys stripped to local
/// names), concatenated text content, children in document order.
#[derive(Debug, Default, Clone)]
pub(crate) struct XmlNode {
    pub(crate) local: String,
    pub(crate) attrs: Vec<(String, String)>,
    pub(crate) text: String,
    pub(crate) children: Vec<XmlNode>,
}

impl XmlNode {
    /// First direct child with this local name.
    pub(crate) fn child(&self, local: &str) -> Option<&XmlNode> {
        self.children.iter().find(|c| c.local == local)
    }

    /// All direct children with this local name, in document order.
    pub(crate) fn children_named<'a>(
        &'a self,
        local: &'a str,
    ) -> impl Iterator<Item = &'a XmlNode> {
        self.children.iter().filter(move |c| c.local == local)
    }

    /// Depth-first search (self included) for the first element with this
    /// local name.
    pub(crate) fn find(&self, local: &str) -> Option<&XmlNode> {
        if self.local == local {
            return Some(self);
        }
        self.children.iter().find_map(|c| c.find(local))
    }

    /// Depth-first collection (self included) of every element with this
    /// local name.
    pub(crate) fn find_all<'a>(&'a self, local: &str, out: &mut Vec<&'a XmlNode>) {
        if self.local == local {
            out.push(self);
        }
        for c in &self.children {
            c.find_all(local, out);
        }
    }

    /// Attribute value by local name (namespace prefix ignored).
    pub(crate) fn attr(&self, local: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == local)
            .map(|(_, v)| v.as_str())
    }

    /// Trimmed text content.
    pub(crate) fn text(&self) -> &str {
        self.text.trim()
    }

    /// Depth-first search that must succeed; a missing element is a typed
    /// [`OnvifError::Parse`] naming what was expected.
    pub(crate) fn require(&self, local: &str) -> Result<&XmlNode, OnvifError> {
        self.find(local)
            .ok_or_else(|| OnvifError::Parse(format!("missing element <{local}>")))
    }

    /// Trimmed text of a required descendant element.
    pub(crate) fn require_text(&self, local: &str) -> Result<String, OnvifError> {
        Ok(self.require(local)?.text().to_string())
    }
}

fn utf8(bytes: &[u8]) -> Result<&str, OnvifError> {
    std::str::from_utf8(bytes).map_err(|_| OnvifError::Parse("response is not utf-8".into()))
}

/// Append the text an entity or character reference in element content
/// stands for. A SOAP document has no DTD, so only the five predefined
/// entities exist; any other name is malformed input.
fn push_reference(text: &mut String, reference: &BytesRef<'_>) -> Result<(), OnvifError> {
    let bad = |detail: String| OnvifError::Parse(format!("bad text content: {detail}"));
    if let Some(ch) = reference
        .resolve_char_ref()
        .map_err(|err| bad(err.to_string()))?
    {
        text.push(ch);
        return Ok(());
    }
    let name: &str = reference;
    let replacement = resolve_predefined_entity(name)
        .ok_or_else(|| bad(format!("unknown entity reference `&{name};`")))?;
    text.push_str(replacement);
    Ok(())
}

/// Parse an XML document into its root [`XmlNode`]. Any malformation —
/// invalid UTF-8, mismatched tags, truncated input, over-deep or over-large
/// documents — is a typed [`OnvifError::Parse`], never a panic.
pub(crate) fn parse_xml(xml: &[u8]) -> Result<XmlNode, OnvifError> {
    let xml = utf8(xml)?;
    // Text is not trimmed by the reader: quick-xml reports an entity
    // reference as its own event, so trimming each text event would drop
    // the spaces around `&amp;`. `XmlNode::text` trims the assembled text.
    let mut reader = Reader::from_str(xml);

    let mut stack: Vec<XmlNode> = Vec::new();
    let mut root: Option<XmlNode> = None;
    let mut nodes: usize = 0;

    fn open(e: &quick_xml::events::BytesStart<'_>) -> Result<XmlNode, OnvifError> {
        let local = e.local_name().as_ref().to_string();
        let mut attrs = Vec::new();
        for attr in e.attributes() {
            let attr = attr.map_err(|err| OnvifError::Parse(format!("bad attribute: {err}")))?;
            let key = attr.key.local_name().as_ref().to_string();
            let value = attr
                .normalized_value(XmlVersion::Implicit1_0)
                .map_err(|err| OnvifError::Parse(format!("bad attribute value: {err}")))?
                .into_owned();
            attrs.push((key, value));
        }
        Ok(XmlNode {
            local,
            attrs,
            ..XmlNode::default()
        })
    }

    fn attach(
        node: XmlNode,
        stack: &mut [XmlNode],
        root: &mut Option<XmlNode>,
    ) -> Result<(), OnvifError> {
        match stack.last_mut() {
            Some(parent) => {
                parent.children.push(node);
                Ok(())
            }
            None if root.is_none() => {
                *root = Some(node);
                Ok(())
            }
            None => Err(OnvifError::Parse("multiple root elements".into())),
        }
    }

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                nodes += 1;
                if stack.len() >= MAX_DEPTH {
                    return Err(OnvifError::Parse("document nested too deeply".into()));
                }
                if nodes > MAX_NODES {
                    return Err(OnvifError::Parse("document has too many elements".into()));
                }
                if stack.is_empty() && root.is_some() {
                    return Err(OnvifError::Parse("multiple root elements".into()));
                }
                stack.push(open(&e)?);
            }
            Ok(Event::Empty(e)) => {
                nodes += 1;
                if nodes > MAX_NODES {
                    return Err(OnvifError::Parse("document has too many elements".into()));
                }
                attach(open(&e)?, &mut stack, &mut root)?;
            }
            Ok(Event::End(_)) => {
                let node = stack
                    .pop()
                    .ok_or_else(|| OnvifError::Parse("unmatched closing tag".into()))?;
                attach(node, &mut stack, &mut root)?;
            }
            Ok(Event::Text(t)) => {
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&t.xml10_content());
                }
            }
            Ok(Event::GeneralRef(r)) => {
                if let Some(top) = stack.last_mut() {
                    push_reference(&mut top.text, &r)?;
                }
            }
            Ok(Event::CData(c)) => {
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&c);
                }
            }
            Ok(Event::Eof) => break,
            // XML declaration, comments, processing instructions, DOCTYPE.
            Ok(_) => {}
            Err(err) => return Err(OnvifError::Parse(format!("invalid xml: {err}"))),
        }
    }

    if !stack.is_empty() {
        return Err(OnvifError::Parse("truncated document".into()));
    }
    root.ok_or_else(|| OnvifError::Parse("empty document".into()))
}

/// Detect a SOAP fault (1.2 `Fault/Code/Value` + `Reason/Text`, or 1.1
/// `faultcode`/`faultstring`) anywhere in the document. Returns
/// `(code, reason)`.
pub(crate) fn extract_fault(doc: &XmlNode) -> Option<(String, String)> {
    let fault = doc.find("Fault")?;

    // SOAP 1.2 shape.
    if let Some(code_el) = fault.child("Code") {
        let mut code = code_el
            .child("Value")
            .map(|v| v.text().to_string())
            .unwrap_or_default();
        if let Some(sub) = code_el
            .find("Subcode")
            .and_then(|s| s.child("Value"))
            .map(|v| v.text().to_string())
            && !sub.is_empty()
        {
            if !code.is_empty() {
                code.push('/');
            }
            code.push_str(&sub);
        }
        let reason = fault
            .child("Reason")
            .and_then(|r| r.child("Text"))
            .map(|t| t.text().to_string())
            .unwrap_or_default();
        return Some((code, reason));
    }

    // SOAP 1.1 shape (some cameras answer 1.1 even to 1.2 requests).
    let code = fault
        .child("faultcode")
        .map(|c| c.text().to_string())
        .unwrap_or_default();
    let reason = fault
        .child("faultstring")
        .map(|s| s.text().to_string())
        .unwrap_or_default();
    if code.is_empty() && reason.is_empty() {
        // A <Fault> with neither shape is still a fault; report it as such.
        return Some(("Fault".to_string(), String::new()));
    }
    Some((code, reason))
}

/// Parse a response document and surface any SOAP fault as a typed error.
/// Returns the root node for the caller's own element extraction.
pub(crate) fn parse_response(body: &[u8]) -> Result<XmlNode, OnvifError> {
    let doc = parse_xml(body)?;
    if let Some((code, reason)) = extract_fault(&doc) {
        return Err(OnvifError::Fault { code, reason });
    }
    Ok(doc)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use assert_matches::assert_matches;

    use super::*;

    // -- digest auth known-answer vectors ----------------------------------
    //
    // Independently computed with Python:
    //   base64.b64encode(hashlib.sha1(nonce + created + password).digest())
    // so the Rust construction is checked against a second implementation,
    // not against itself.

    #[test]
    fn password_digest_known_answer() {
        // nonce = bytes 0x00..0x0f, created/password as literals below:
        // python: b64encode(sha1(bytes(range(16)) + b"2026-08-15T00:00:00Z"
        //         + b"userpassword").digest()) = "XqfEVHj+i1JU/ZoNa6kAWgXuNRU="
        let nonce: Vec<u8> = (0u8..16).collect();
        assert_eq!(
            password_digest(&nonce, "2026-08-15T00:00:00Z", "userpassword"),
            "XqfEVHj+i1JU/ZoNa6kAWgXuNRU="
        );
    }

    #[test]
    fn password_digest_known_answer_second_vector() {
        // python: b64encode(sha1(b"abcdefghijklmnop"
        //         + b"2010-09-16T07:50:45Z" + b"s3cr3t").digest())
        //         = "UHReNhwE1emUzyHSatNPAgk+Jw8="
        assert_eq!(
            password_digest(b"abcdefghijklmnop", "2010-09-16T07:50:45Z", "s3cr3t"),
            "UHReNhwE1emUzyHSatNPAgk+Jw8="
        );
    }

    #[test]
    fn username_token_header_golden() {
        let nonce: Vec<u8> = (0u8..16).collect();
        let header = username_token_header("admin", "userpassword", &nonce, "2026-08-15T00:00:00Z");
        // The header carries the digest from the known-answer vector, the
        // base64 of the raw nonce, and the created timestamp verbatim.
        assert!(header.contains("<wsse:Username>admin</wsse:Username>"));
        assert!(header.contains(">XqfEVHj+i1JU/ZoNa6kAWgXuNRU=</wsse:Password>"));
        assert!(header.contains("<wsse:Nonce EncodingType="));
        assert!(header.contains(">AAECAwQFBgcICQoLDA0ODw==</wsse:Nonce>"));
        assert!(header.contains("<wsu:Created>2026-08-15T00:00:00Z</wsu:Created>"));
        assert!(header.contains("#PasswordDigest\""));
    }

    #[test]
    fn username_is_escaped_in_token_header() {
        let header = username_token_header("a<b>&\"c", "pw", b"0123456789abcdef", "t");
        assert!(header.contains("<wsse:Username>a&lt;b&gt;&amp;&quot;c</wsse:Username>"));
    }

    // -- envelope golden tests ---------------------------------------------

    #[test]
    fn envelope_without_header() {
        let env = envelope(None, "<x/>");
        assert_eq!(
            env,
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\">\
             <s:Body><x/></s:Body></s:Envelope>"
        );
    }

    #[test]
    fn envelope_with_header_wraps_header_element() {
        let env = envelope(Some("<h/>"), "<x/>");
        assert!(env.contains("<s:Header><h/></s:Header><s:Body><x/></s:Body>"));
    }

    #[test]
    fn envelope_round_trips_through_parser() {
        let nonce = [7u8; 16];
        let header = username_token_header("admin", "pw", &nonce, "2026-08-15T00:00:00Z");
        let env = envelope(Some(&header), "<a:Probe xmlns:a=\"urn:x\"/>");
        let doc = parse_xml(env.as_bytes()).unwrap();
        assert_eq!(doc.local, "Envelope");
        assert_eq!(doc.find("Username").unwrap().text(), "admin");
        assert!(doc.find("Probe").is_some());
    }

    #[test]
    fn xml_escape_covers_all_five() {
        assert_eq!(xml_escape("<&>\"'"), "&lt;&amp;&gt;&quot;&apos;");
        assert_eq!(xml_escape("plain"), "plain");
    }

    // -- parser malformation tests -----------------------------------------

    #[test]
    fn malformed_xml_is_a_typed_error() {
        for bad in [
            &b"<a><b></a>"[..], // mismatched tags
            b"<a>",             // truncated
            b"",                // empty
            b"not xml at all",  // no element
            b"<a/><b/>",        // multiple roots
            b"<a attr=></a>",   // broken attribute
            b"\xff\xfe<a/>",    // invalid utf-8
        ] {
            assert_matches!(parse_xml(bad), Err(OnvifError::Parse(_)), "input: {bad:?}");
        }
    }

    #[test]
    fn overly_deep_document_is_rejected() {
        let mut doc = String::new();
        for _ in 0..70 {
            doc.push_str("<a>");
        }
        for _ in 0..70 {
            doc.push_str("</a>");
        }
        assert_matches!(parse_xml(doc.as_bytes()), Err(OnvifError::Parse(_)));
    }

    #[test]
    fn parses_namespaced_document_by_local_name() {
        let xml = br#"<?xml version="1.0"?>
            <SOAP-ENV:Envelope xmlns:SOAP-ENV="http://www.w3.org/2003/05/soap-envelope">
              <SOAP-ENV:Body>
                <ns1:GetDeviceInformationResponse xmlns:ns1="http://www.onvif.org/ver10/device/wsdl">
                  <ns1:Manufacturer>ExampleCorp</ns1:Manufacturer>
                  <ns1:Model>EC-2000 &amp; Co</ns1:Model>
                </ns1:GetDeviceInformationResponse>
              </SOAP-ENV:Body>
            </SOAP-ENV:Envelope>"#;
        let doc = parse_xml(xml).unwrap();
        assert_eq!(doc.find("Manufacturer").unwrap().text(), "ExampleCorp");
        assert_eq!(doc.find("Model").unwrap().text(), "EC-2000 & Co");
    }

    /// quick-xml reports references as their own events: character
    /// references resolve, the spaces around them survive, attribute values
    /// unescape, and a name no DTD declares is malformed input.
    #[test]
    fn references_resolve_in_text_and_attributes() {
        let xml = br#"<a><b v="x &lt; y">A &#x42; &#67;&apos;s &quot;d&quot;</b></a>"#;
        let doc = parse_xml(xml).unwrap();
        let b = doc.child("b").unwrap();
        assert_eq!(b.text(), r#"A B C's "d""#);
        assert_eq!(b.attr("v"), Some("x < y"));

        let err = parse_xml(b"<a>&bogus;</a>").unwrap_err();
        assert_matches!(err, OnvifError::Parse(msg) => assert!(msg.contains("bogus"), "{msg}"));
    }

    #[test]
    fn cdata_and_attributes_are_read() {
        let xml = br#"<a><b token="t1" ns:x="y" xmlns:ns="urn:n"><![CDATA[raw <text>]]></b></a>"#;
        let doc = parse_xml(xml).unwrap();
        let b = doc.child("b").unwrap();
        assert_eq!(b.attr("token"), Some("t1"));
        assert_eq!(b.attr("x"), Some("y"));
        assert_eq!(b.text(), "raw <text>");
    }

    // -- fault extraction ---------------------------------------------------

    #[test]
    fn soap12_fault_is_typed() {
        let xml = br#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope">
          <s:Body><s:Fault>
            <s:Code><s:Value>s:Sender</s:Value>
              <s:Subcode><s:Value>ter:NotAuthorized</s:Value></s:Subcode>
            </s:Code>
            <s:Reason><s:Text xml:lang="en">The action requested requires authorization</s:Text></s:Reason>
          </s:Fault></s:Body></s:Envelope>"#;
        let err = parse_response(xml).unwrap_err();
        assert_matches!(err, OnvifError::Fault { code, reason } => {
            assert_eq!(code, "s:Sender/ter:NotAuthorized");
            assert_eq!(reason, "The action requested requires authorization");
        });
    }

    #[test]
    fn soap11_fault_is_typed() {
        let xml = br#"<Envelope><Body><Fault>
            <faultcode>SOAP-ENV:Client</faultcode>
            <faultstring>Bad request</faultstring>
          </Fault></Body></Envelope>"#;
        let err = parse_response(xml).unwrap_err();
        assert_matches!(err, OnvifError::Fault { code, reason } => {
            assert_eq!(code, "SOAP-ENV:Client");
            assert_eq!(reason, "Bad request");
        });
    }

    #[test]
    fn empty_fault_is_still_a_fault() {
        let err = parse_response(b"<Envelope><Body><Fault/></Body></Envelope>").unwrap_err();
        assert_matches!(err, OnvifError::Fault { .. });
    }

    #[test]
    fn non_fault_response_passes_through() {
        let doc = parse_response(b"<Envelope><Body><Ok/></Body></Envelope>").unwrap();
        assert!(doc.find("Ok").is_some());
    }
}
