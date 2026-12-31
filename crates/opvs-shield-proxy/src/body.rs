use std::collections::VecDeque;
use std::io::{Cursor, Read};
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use flate2::read::{DeflateDecoder, GzDecoder, ZlibDecoder};
use http::header::{
    HeaderMap, HeaderName, HeaderValue, ACCEPT_RANGES, CONNECTION, CONTENT_ENCODING,
    CONTENT_LENGTH, CONTENT_TYPE, ETAG, TE, TRAILER, TRANSFER_ENCODING, UPGRADE,
};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::{Body, Frame, Incoming, SizeHint};

/// Потолок буферизации ответа (и лимит декомпрессии против zip-bomb) по умолчанию: 12 МБ.
pub const DEFAULT_MAX_BUFFER_BYTES: usize = 12 * 1024 * 1024;
const MAX_CONTENT_ENCODING_LAYERS: usize = 4;

pub type ProxyBody = BoxBody<Bytes, hyper::Error>;

pub fn full_body(data: impl Into<Bytes>) -> ProxyBody {
    Full::new(data.into())
        .map_err(|never| match never {})
        .boxed()
}

pub fn empty_body() -> ProxyBody {
    Empty::<Bytes>::new()
        .map_err(|never| match never {})
        .boxed()
}

pub fn boxed_incoming(body: Incoming) -> ProxyBody {
    body.boxed()
}

/// Результат ограниченного сбора тела: если размер превысил лимит на лету (например, при chunked/H2
/// без `Content-Length`), уже прочитанные чанки не теряются и стримятся дальше через `ChainBody`.
pub enum LimitedBody {
    Complete(Bytes),
    Exceeded(ProxyBody),
}

/// Считывает тело `Incoming` в память не более `max_bytes`.
/// При превышении лимита возвращает стриминговый `ProxyBody`, бесшовно склеивающий уже
/// прочитанный префикс и остаток исходного потока.
pub async fn collect_body_limited(
    mut body: Incoming,
    max_bytes: usize,
) -> Result<LimitedBody, hyper::Error> {
    let mut chunks: VecDeque<Bytes> = VecDeque::new();
    let mut total = 0usize;

    while let Some(frame_res) = body.frame().await {
        let frame = frame_res?;
        if let Ok(data) = frame.into_data() {
            if data.is_empty() {
                continue;
            }
            total = total.saturating_add(data.len());
            chunks.push_back(data);
            if total > max_bytes {
                return Ok(LimitedBody::Exceeded(chain_prefix_and_incoming(
                    chunks, body,
                )));
            }
        }
    }

    if chunks.is_empty() {
        return Ok(LimitedBody::Complete(Bytes::new()));
    }
    if chunks.len() == 1 {
        return Ok(LimitedBody::Complete(
            chunks.pop_front().unwrap_or_default(),
        ));
    }

    let mut flat = Vec::with_capacity(total);
    for chunk in chunks {
        flat.extend_from_slice(&chunk);
    }
    Ok(LimitedBody::Complete(Bytes::from(flat)))
}

struct ChainBody {
    prefix: VecDeque<Bytes>,
    rest: Incoming,
}

impl Body for ChainBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        if let Some(buf) = self.prefix.pop_front() {
            return Poll::Ready(Some(Ok(Frame::data(buf))));
        }
        Pin::new(&mut self.rest).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.prefix.is_empty() && self.rest.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        let prefix_len: u64 = self.prefix.iter().map(|b| b.len() as u64).sum();
        let rest_hint = self.rest.size_hint();
        let mut hint = SizeHint::new();
        hint.set_lower(prefix_len.saturating_add(rest_hint.lower()));
        if let Some(upper) = rest_hint.upper() {
            hint.set_upper(prefix_len.saturating_add(upper));
        }
        hint
    }
}

fn chain_prefix_and_incoming(prefix: VecDeque<Bytes>, rest: Incoming) -> ProxyBody {
    BoxBody::new(ChainBody { prefix, rest })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentEncoding {
    Gzip,
    Deflate,
    Brotli,
    Zstd,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncodingParse {
    Encodings(Vec<ContentEncoding>),
    Unsupported(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecompressError {
    LimitExceeded,
    CorruptStream(String),
}

impl std::fmt::Display for DecompressError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LimitExceeded => write!(f, "decompressed body exceeded safety limit"),
            Self::CorruptStream(msg) => write!(f, "failed to decompress body: {msg}"),
        }
    }
}

impl std::error::Error for DecompressError {}

/// Парсит заголовок(и) `Content-Encoding` в порядке их применения сервером.
/// Декомпрессия выполняется в обратном порядке (RFC 9110).
pub fn parse_content_encodings(headers: &HeaderMap) -> EncodingParse {
    let mut out = Vec::new();
    for val in headers.get_all(CONTENT_ENCODING) {
        let Ok(raw) = val.to_str() else {
            return EncodingParse::Unsupported("non-ascii".to_string());
        };
        for token in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let enc = match token.to_ascii_lowercase().as_str() {
                "identity" => continue,
                "gzip" | "x-gzip" => ContentEncoding::Gzip,
                "deflate" => ContentEncoding::Deflate,
                "br" => ContentEncoding::Brotli,
                "zstd" | "x-zstd" => ContentEncoding::Zstd,
                other => return EncodingParse::Unsupported(other.to_string()),
            };
            if out.len() >= MAX_CONTENT_ENCODING_LAYERS {
                return EncodingParse::Unsupported("too-many-layers".to_string());
            }
            out.push(enc);
        }
    }
    EncodingParse::Encodings(out)
}

/// Декодирует сжатое тело с жёстким лимитом `max_output_bytes` на каждый слой (защита от zip-bomb).
pub fn decompress_bytes(
    raw: &[u8],
    encodings: &[ContentEncoding],
    max_output_bytes: usize,
) -> Result<Vec<u8>, DecompressError> {
    if encodings.len() > MAX_CONTENT_ENCODING_LAYERS {
        return Err(DecompressError::CorruptStream(
            "too many content-encoding layers".to_string(),
        ));
    }
    if encodings.is_empty() {
        if raw.len() > max_output_bytes {
            return Err(DecompressError::LimitExceeded);
        }
        return Ok(raw.to_vec());
    }

    let mut current = raw.to_vec();
    for &enc in encodings.iter().rev() {
        current = decompress_single_layer(&current, enc, max_output_bytes)?;
    }
    Ok(current)
}

fn read_limited<R: Read>(mut reader: R, max_bytes: usize) -> Result<Vec<u8>, DecompressError> {
    let cap = max_bytes.saturating_add(1) as u64;
    let mut out = Vec::new();
    let mut limited = (&mut reader).take(cap);
    limited
        .read_to_end(&mut out)
        .map_err(|e| DecompressError::CorruptStream(e.to_string()))?;
    if out.len() > max_bytes {
        return Err(DecompressError::LimitExceeded);
    }
    Ok(out)
}

fn decompress_single_layer(
    raw: &[u8],
    encoding: ContentEncoding,
    max_bytes: usize,
) -> Result<Vec<u8>, DecompressError> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    match encoding {
        ContentEncoding::Gzip => read_limited(GzDecoder::new(Cursor::new(raw)), max_bytes),
        ContentEncoding::Deflate => {
            // HTTP `deflate` на практике бывает и zlib-framed (RFC 1950), и raw deflate (RFC 1951)
            match read_limited(ZlibDecoder::new(Cursor::new(raw)), max_bytes) {
                Ok(ok) => Ok(ok),
                Err(DecompressError::LimitExceeded) => Err(DecompressError::LimitExceeded),
                Err(_) => read_limited(DeflateDecoder::new(Cursor::new(raw)), max_bytes),
            }
        }
        ContentEncoding::Brotli => {
            let dec = brotli_decompressor::Decompressor::new(Cursor::new(raw), 4096);
            read_limited(dec, max_bytes)
        }
        ContentEncoding::Zstd => {
            let dec = ruzstd::decoding::StreamingDecoder::new(Cursor::new(raw))
                .map_err(|e| DecompressError::CorruptStream(e.to_string()))?;
            read_limited(dec, max_bytes)
        }
    }
}

/// Извлекает заявленный `Content-Length`, если он корректен.
pub fn content_length_hint(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

/// Убирает hop-by-hop заголовки и `Alt-Svc` (чтобы клиент не уходил в HTTP/3/QUIC мимо прокси).
/// Критично для корректного моста HTTP/1.1 <-> HTTP/2 в `hyper`.
pub fn strip_hop_by_hop_headers(headers: &mut HeaderMap) {
    let mut dynamic_hop: Vec<HeaderName> = Vec::new();
    for val in headers.get_all(CONNECTION) {
        if let Ok(s) = val.to_str() {
            for tok in s.split(',').map(str::trim).filter(|t| !t.is_empty()) {
                if let Ok(name) = HeaderName::from_bytes(tok.as_bytes()) {
                    dynamic_hop.push(name);
                }
            }
        }
    }

    for name in dynamic_hop {
        headers.remove(name);
    }

    headers.remove(CONNECTION);
    headers.remove(TRANSFER_ENCODING);
    headers.remove(UPGRADE);
    headers.remove(TRAILER);
    headers.remove(HeaderName::from_static("keep-alive"));
    headers.remove(HeaderName::from_static("proxy-connection"));
    headers.remove(HeaderName::from_static("proxy-authenticate"));
    headers.remove(HeaderName::from_static("proxy-authorization"));
    headers.remove(HeaderName::from_static("alt-svc"));

    // В HTTP/2 допустим только `te: trailers`
    let keep_te_trailers = headers
        .get(TE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("trailers"));
    if !keep_te_trailers {
        headers.remove(TE);
    }
}

/// Готовит заголовки переписанного ответа: отдаём WebView2 по `127.0.0.1` разжатое тело без
/// повторного сжатия, чистим устаревшие `Content-Encoding`/`ETag`/`Accept-Ranges` и ставим
/// точный `Content-Length`.
pub fn prepare_rewritten_response_headers(
    headers: &mut HeaderMap,
    new_body_len: usize,
    content_type_override: Option<&str>,
) {
    headers.remove(CONTENT_ENCODING);
    headers.remove(TRANSFER_ENCODING);
    headers.remove(CONTENT_LENGTH);
    headers.remove(ETAG);
    headers.remove(ACCEPT_RANGES);
    headers.remove(HeaderName::from_static("content-md5"));
    headers.remove(HeaderName::from_static("alt-svc"));

    if let Some(ct) = content_type_override {
        if let Ok(val) = HeaderValue::from_str(ct) {
            headers.insert(CONTENT_TYPE, val);
        }
    }

    if let Ok(len_val) = HeaderValue::from_str(&new_body_len.to_string()) {
        headers.insert(CONTENT_LENGTH, len_val);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::{DeflateEncoder, GzEncoder, ZlibEncoder};
    use flate2::Compression;
    use std::io::Write;

    #[test]
    fn decompress_supports_gzip_zlib_raw_deflate_brotli_and_zstd() {
        let payload = b"OPVS Shield v2 proxy body test payload 1234567890";

        // 1. gzip
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(payload).unwrap();
        let gz_bytes = gz.finish().unwrap();
        assert_eq!(
            decompress_bytes(&gz_bytes, &[ContentEncoding::Gzip], 1024).unwrap(),
            payload
        );

        // 2. zlib-framed deflate
        let mut zl = ZlibEncoder::new(Vec::new(), Compression::default());
        zl.write_all(payload).unwrap();
        let zl_bytes = zl.finish().unwrap();
        assert_eq!(
            decompress_bytes(&zl_bytes, &[ContentEncoding::Deflate], 1024).unwrap(),
            payload
        );

        // 3. raw deflate
        let mut df = DeflateEncoder::new(Vec::new(), Compression::default());
        df.write_all(payload).unwrap();
        let df_bytes = df.finish().unwrap();
        assert_eq!(
            decompress_bytes(&df_bytes, &[ContentEncoding::Deflate], 1024).unwrap(),
            payload
        );

        // 4. brotli (валидный пустой поток RFC 7932: WBITS=16, ISLAST=1, ISLASTEMPTY=1)
        assert_eq!(
            decompress_bytes(&[0x06], &[ContentEncoding::Brotli], 1024).unwrap(),
            b""
        );

        // 5. zstd (валидный raw-блок RFC 8878 для "hello")
        let zstd_hello: [u8; 14] = [
            0x28, 0xB5, 0x2F, 0xFD, // magic
            0x20, // FHD: Single_Segment=1, FCS=1 byte
            0x05, // FCS = 5
            0x29, 0x00, 0x00, // Last_Block=1, Raw=0, Size=5
            b'h', b'e', b'l', b'l', b'o',
        ];
        assert_eq!(
            decompress_bytes(&zstd_hello, &[ContentEncoding::Zstd], 1024).unwrap(),
            b"hello"
        );
    }

    #[test]
    fn decompress_enforces_zip_bomb_limit() {
        let big = vec![b'A'; 4096];
        let mut gz = GzEncoder::new(Vec::new(), Compression::best());
        gz.write_all(&big).unwrap();
        let compressed = gz.finish().unwrap();
        assert!(compressed.len() < 128);

        let res = decompress_bytes(&compressed, &[ContentEncoding::Gzip], 1024);
        assert_eq!(res, Err(DecompressError::LimitExceeded));
    }

    #[test]
    fn parse_content_encodings_handles_stacked_and_unknown() {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_ENCODING, HeaderValue::from_static("gzip, br"));
        assert_eq!(
            parse_content_encodings(&headers),
            EncodingParse::Encodings(vec![ContentEncoding::Gzip, ContentEncoding::Brotli])
        );

        headers.insert(CONTENT_ENCODING, HeaderValue::from_static("lz4"));
        assert_eq!(
            parse_content_encodings(&headers),
            EncodingParse::Unsupported("lz4".to_string())
        );

        headers.insert(
            CONTENT_ENCODING,
            HeaderValue::from_static("gzip, br, deflate, zstd, gzip"),
        );
        assert_eq!(
            parse_content_encodings(&headers),
            EncodingParse::Unsupported("too-many-layers".to_string())
        );
    }

    #[test]
    fn header_normalizers_strip_hop_by_hop_alt_svc_and_set_length() {
        let mut headers = HeaderMap::new();
        headers.insert(
            CONNECTION,
            HeaderValue::from_static("keep-alive, x-custom-hop"),
        );
        headers.insert(
            HeaderName::from_static("x-custom-hop"),
            HeaderValue::from_static("1"),
        );
        headers.insert(
            HeaderName::from_static("alt-svc"),
            HeaderValue::from_static("h3=\":443\""),
        );
        headers.insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        headers.insert(ETAG, HeaderValue::from_static("\"abc\""));
        headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        headers.insert(
            HeaderName::from_static("x-keep"),
            HeaderValue::from_static("ok"),
        );

        strip_hop_by_hop_headers(&mut headers);
        assert!(!headers.contains_key(CONNECTION));
        assert!(!headers.contains_key("x-custom-hop"));
        assert!(!headers.contains_key("alt-svc"));
        assert_eq!(headers.get("x-keep").unwrap(), "ok");

        prepare_rewritten_response_headers(
            &mut headers,
            42,
            Some("application/json; charset=utf-8"),
        );
        assert!(!headers.contains_key(CONTENT_ENCODING));
        assert!(!headers.contains_key(ETAG));
        assert!(!headers.contains_key(ACCEPT_RANGES));
        assert_eq!(headers.get(CONTENT_LENGTH).unwrap(), "42");
        assert_eq!(
            headers.get(CONTENT_TYPE).unwrap(),
            "application/json; charset=utf-8"
        );
    }
}
