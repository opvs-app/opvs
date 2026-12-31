use serde_json::{json, Value};

use super::{should_inspect_surgeon_target, CdpTarget, CDP_FETCH_URL_PATTERNS};

const MAX_CDP_CONTENT_LENGTH: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CdpHeader {
    pub(crate) name: String,
    pub(crate) value: String,
}

pub(crate) fn build_fetch_enable_params() -> String {
    let patterns: Vec<Value> = CDP_FETCH_URL_PATTERNS
        .iter()
        .map(|pat| {
            json!({
                "urlPattern": pat,
                "requestStage": "Response"
            })
        })
        .collect();
    json!({ "patterns": patterns }).to_string()
}

pub(crate) fn parse_response_headers(params: &Value) -> Vec<CdpHeader> {
    params
        .get("responseHeaders")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let name = item.get("name")?.as_str()?.to_string();
                    let value = item.get("value")?.as_str()?.to_string();
                    Some(CdpHeader { name, value })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn find_header<'a>(headers: &'a [CdpHeader], wanted: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case(wanted))
        .map(|h| h.value.as_str())
}

/// Проверяет, стоит ли вычитывать тело ответа через `Fetch.getResponseBody`.
/// Отсекает CORS preflight, редиректы, бинарники и гигантские ответы до вызова CDP.
pub(crate) fn should_inspect_paused_response(
    url: &str,
    method: &str,
    status_code: Option<i64>,
    has_error: bool,
    headers: &[CdpHeader],
) -> Option<CdpTarget> {
    if has_error {
        return None;
    }
    let status_u16 = status_code.and_then(|c| u16::try_from(c).ok())?;
    let ct_raw = find_header(headers, "content-type");
    let target = should_inspect_surgeon_target(url, method, status_u16, ct_raw)?;

    if let Some(cl_raw) = find_header(headers, "content-length") {
        if let Ok(len) = cl_raw.trim().parse::<u64>() {
            if len > MAX_CDP_CONTENT_LENGTH {
                return None;
            }
        }
    }

    Some(target)
}

/// Убирает hop-by-hop и сжимающие заголовки (`content-encoding`, `content-length`, `transfer-encoding`),
/// потому что `Fetch.fulfillRequest` отдаёт уже декодированное и пропатченное тело.
pub(crate) fn filter_response_headers(
    headers: &[CdpHeader],
    content_type_override: Option<&str>,
) -> Vec<Value> {
    let mut out = Vec::with_capacity(headers.len() + 1);
    for h in headers {
        if h.name.eq_ignore_ascii_case("content-encoding")
            || h.name.eq_ignore_ascii_case("content-length")
            || h.name.eq_ignore_ascii_case("transfer-encoding")
        {
            continue;
        }
        if content_type_override.is_some() && h.name.eq_ignore_ascii_case("content-type") {
            continue;
        }
        out.push(json!({ "name": h.name, "value": h.value }));
    }
    if let Some(ct) = content_type_override {
        out.push(json!({ "name": "Content-Type", "value": ct }));
    }
    out
}

#[cfg(windows)]
mod imp {
    use base64::engine::general_purpose::STANDARD as B64;
    use base64::Engine as _;
    use serde_json::{json, Value};
    use tracing::{info, warn};
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2, ICoreWebView2DevToolsProtocolEventReceiver,
    };
    use webview2_com::{
        take_pwstr, CallDevToolsProtocolMethodCompletedHandler,
        DevToolsProtocolEventReceivedEventHandler,
    };
    use windows_core::{HSTRING, PWSTR};

    use super::{
        build_fetch_enable_params, filter_response_headers, parse_response_headers,
        should_inspect_paused_response,
    };
    use crate::adblock::BlockerKind;
    use crate::shield::transform_response;
    use crate::WebStore;

    /// Удерживает живой COM-объект ресивера `Fetch.requestPaused`,
    /// чтобы WebView2 не отписал события CDP после выхода из `configure_core`.
    pub struct CdpSurgeonHandle {
        _paused_receiver: ICoreWebView2DevToolsProtocolEventReceiver,
    }

    fn call_cdp_fire_and_forget(core: &ICoreWebView2, method: &str, params_json: &str) {
        unsafe {
            let _ = core.CallDevToolsProtocolMethod(
                &HSTRING::from(method),
                &HSTRING::from(params_json),
                None,
            );
        }
    }

    fn continue_response(core: &ICoreWebView2, request_id: &str) {
        let params = json!({ "requestId": request_id }).to_string();
        call_cdp_fire_and_forget(core, "Fetch.continueResponse", &params);
    }

    fn continue_request(core: &ICoreWebView2, request_id: &str) {
        let params = json!({ "requestId": request_id }).to_string();
        call_cdp_fire_and_forget(core, "Fetch.continueRequest", &params);
    }

    fn resume_paused(core: &ICoreWebView2, request_id: &str, is_response_stage: bool) {
        if is_response_stage {
            continue_response(core, request_id);
        } else {
            continue_request(core, request_id);
        }
    }

    /// Подключает CDP Response Surgeon (`Fetch.enable` на стадии `Response`) к `ICoreWebView2`.
    ///
    /// # Safety
    /// Вызывающий обязан передавать валидный COM-интерфейс `core` на том же STA-потоке,
    /// на котором создан WebView2, и отпускать возвращённый [`CdpSurgeonHandle`] до
    /// закрытия контроллера WebView2.
    pub unsafe fn attach(core: &ICoreWebView2, store: &WebStore) -> Option<CdpSurgeonHandle> {
        let receiver = match core
            .GetDevToolsProtocolEventReceiver(&HSTRING::from("Fetch.requestPaused"))
        {
            Ok(r) => r,
            Err(err) => {
                warn!("OPVS Shield CDP: не удалось получить receiver Fetch.requestPaused: {err}");
                return None;
            }
        };

        let core_ev = core.clone();
        let store_ev = store.clone();

        let paused_handler =
            DevToolsProtocolEventReceivedEventHandler::create(Box::new(move |_sender, args| {
                let Some(args) = args else {
                    return Ok(());
                };
                let mut raw_json = PWSTR::null();
                if args.ParameterObjectAsJson(&mut raw_json).is_err() {
                    return Ok(());
                }
                let params_str = take_pwstr(raw_json);
                let Ok(params) = serde_json::from_str::<Value>(&params_str) else {
                    return Ok(());
                };
                let Some(request_id) = params
                    .get("requestId")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                else {
                    return Ok(());
                };

                let status_code = params.get("responseStatusCode").and_then(|v| v.as_i64());
                let has_error = params.get("responseErrorReason").is_some();
                let is_response_stage = status_code.is_some() || has_error;

                // Если выбран внешний MV3-блокировщик или домен в белом списке — сразу пропускаем
                let ab = store_ev.adblock();
                let page_url = store_ev.current_url().unwrap_or_default();
                if ab.active_blocker() != BlockerKind::Builtin
                    || (!page_url.is_empty() && ab.is_host_whitelisted(&page_url))
                {
                    resume_paused(&core_ev, &request_id, is_response_stage);
                    return Ok(());
                }

                let url = params
                    .get("request")
                    .and_then(|r| r.get("url"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let method = params
                    .get("request")
                    .and_then(|r| r.get("method"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("GET");
                let headers = parse_response_headers(&params);

                if should_inspect_paused_response(&url, method, status_code, has_error, &headers)
                    .is_none()
                {
                    resume_paused(&core_ev, &request_id, is_response_stage);
                    return Ok(());
                }

                let response_code = status_code.unwrap_or(200);
                let get_body_params = json!({ "requestId": request_id }).to_string();
                let core_body = core_ev.clone();
                let store_body = store_ev.clone();
                let req_id_cb = request_id.clone();

                let body_handler = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(
                    move |err, result_json: String| {
                        if err.is_err() {
                            continue_response(&core_body, &req_id_cb);
                            return Ok(());
                        }
                        let Ok(parsed) = serde_json::from_str::<Value>(&result_json) else {
                            continue_response(&core_body, &req_id_cb);
                            return Ok(());
                        };
                        let Some(raw_body) = parsed.get("body").and_then(|v| v.as_str()) else {
                            continue_response(&core_body, &req_id_cb);
                            return Ok(());
                        };
                        let is_b64 = parsed
                            .get("base64Encoded")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);

                        let body_text = if is_b64 {
                            let Ok(bytes) = B64.decode(raw_body) else {
                                continue_response(&core_body, &req_id_cb);
                                return Ok(());
                            };
                            match String::from_utf8(bytes) {
                                Ok(s) => s,
                                Err(_) => {
                                    continue_response(&core_body, &req_id_cb);
                                    return Ok(());
                                }
                            }
                        } else {
                            raw_body.to_string()
                        };

                        let ab = store_body.adblock();
                        let Some(outcome) =
                            transform_response(&url, &body_text, Some(ab.shield_counters()))
                        else {
                            continue_response(&core_body, &req_id_cb);
                            return Ok(());
                        };

                        ab.inc_blocked_count();
                        let short_url: String = url.chars().take(96).collect();
                        info!(
                            target = ?outcome.target,
                            removed = outcome.removed_count,
                            url = %short_url,
                            "OPVS Shield CDP patched response"
                        );

                        let filtered_headers =
                            filter_response_headers(&headers, outcome.content_type_override);
                        let encoded_body = B64.encode(outcome.body.as_bytes());
                        let fulfill_params = json!({
                            "requestId": req_id_cb,
                            "responseCode": response_code,
                            "responseHeaders": filtered_headers,
                            "body": encoded_body,
                        })
                        .to_string();

                        let core_fallback = core_body.clone();
                        let req_id_fb = req_id_cb.clone();
                        let fulfill_handler = CallDevToolsProtocolMethodCompletedHandler::create(
                            Box::new(move |fulfill_err, _| {
                                if let Err(e) = fulfill_err {
                                    warn!("OPVS Shield CDP: Fetch.fulfillRequest failed: {e}");
                                    continue_response(&core_fallback, &req_id_fb);
                                }
                                Ok(())
                            }),
                        );

                        if core_body
                            .CallDevToolsProtocolMethod(
                                &HSTRING::from("Fetch.fulfillRequest"),
                                &HSTRING::from(fulfill_params),
                                &fulfill_handler,
                            )
                            .is_err()
                        {
                            continue_response(&core_body, &req_id_cb);
                        }
                        Ok(())
                    },
                ));

                if core_ev
                    .CallDevToolsProtocolMethod(
                        &HSTRING::from("Fetch.getResponseBody"),
                        &HSTRING::from(get_body_params),
                        &body_handler,
                    )
                    .is_err()
                {
                    continue_response(&core_ev, &request_id);
                }

                Ok(())
            }));

        let mut token = std::mem::zeroed();
        if let Err(err) = receiver.add_DevToolsProtocolEventReceived(&paused_handler, &mut token) {
            warn!("OPVS Shield CDP: не удалось подписаться на Fetch.requestPaused: {err}");
            return None;
        }

        let enable_params = build_fetch_enable_params();
        let enable_handler =
            CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |err, _| {
                if let Err(e) = err {
                    warn!("OPVS Shield CDP: Fetch.enable вернул ошибку: {e}");
                } else {
                    info!(
                        patterns = crate::shield::CDP_FETCH_URL_PATTERNS.len(),
                        "OPVS Shield CDP Response Surgeon active"
                    );
                }
                Ok(())
            }));
        if let Err(err) = core.CallDevToolsProtocolMethod(
            &HSTRING::from("Fetch.enable"),
            &HSTRING::from(enable_params),
            &enable_handler,
        ) {
            warn!("OPVS Shield CDP: не удалось вызвать Fetch.enable: {err}");
            return None;
        }

        Some(CdpSurgeonHandle {
            _paused_receiver: receiver,
        })
    }
}

#[cfg(windows)]
pub use imp::{attach, CdpSurgeonHandle};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetch_enable_params_include_all_patterns_at_response_stage() {
        let raw = build_fetch_enable_params();
        let val: Value = serde_json::from_str(&raw).unwrap();
        let pats = val["patterns"].as_array().unwrap();
        assert_eq!(pats.len(), CDP_FETCH_URL_PATTERNS.len());
        for p in pats {
            assert_eq!(p["requestStage"], "Response");
            assert!(p["urlPattern"].as_str().is_some());
        }
    }

    #[test]
    fn paused_response_filter_skips_preflight_errors_and_binary() {
        let json_hdr = vec![CdpHeader {
            name: "Content-Type".into(),
            value: "application/json; charset=utf-8".into(),
        }];
        assert_eq!(
            should_inspect_paused_response(
                "https://www.youtube.com/youtubei/v1/player?prettyPrint=false",
                "POST",
                Some(200),
                false,
                &json_hdr
            ),
            Some(CdpTarget::YouTubePlayerApi)
        );
        let multipart_hdr = vec![CdpHeader {
            name: "Content-Type".into(),
            value: "multipart/mixed; boundary=yt_bound".into(),
        }];
        assert_eq!(
            should_inspect_paused_response(
                "https://www.youtube.com/youtubei/v1/get_watch?prettyPrint=false",
                "POST",
                Some(200),
                false,
                &multipart_hdr
            ),
            Some(CdpTarget::YouTubePlayerApi)
        );
        assert_eq!(
            should_inspect_paused_response(
                "https://www.youtube.com/youtubei/v1/player",
                "OPTIONS",
                Some(200),
                false,
                &json_hdr
            ),
            None
        );
        assert_eq!(
            should_inspect_paused_response(
                "https://www.youtube.com/youtubei/v1/player",
                "POST",
                Some(304),
                false,
                &json_hdr
            ),
            None
        );
        let bin_hdr = vec![CdpHeader {
            name: "Content-Type".into(),
            value: "video/mp4".into(),
        }];
        assert_eq!(
            should_inspect_paused_response(
                "https://www.youtube.com/watch?v=abc",
                "GET",
                Some(200),
                false,
                &bin_hdr
            ),
            None
        );
    }

    #[test]
    fn filter_response_headers_strips_encoding_and_length_keeps_cors() {
        let headers = vec![
            CdpHeader {
                name: "Content-Encoding".into(),
                value: "gzip".into(),
            },
            CdpHeader {
                name: "Content-Length".into(),
                value: "12345".into(),
            },
            CdpHeader {
                name: "Transfer-Encoding".into(),
                value: "chunked".into(),
            },
            CdpHeader {
                name: "Access-Control-Allow-Origin".into(),
                value: "https://open.spotify.com".into(),
            },
            CdpHeader {
                name: "Content-Type".into(),
                value: "text/plain".into(),
            },
        ];

        let kept = filter_response_headers(&headers, Some("application/json; charset=utf-8"));
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0]["name"], "Access-Control-Allow-Origin");
        assert_eq!(kept[1]["name"], "Content-Type");
        assert_eq!(kept[1]["value"], "application/json; charset=utf-8");
    }
}
