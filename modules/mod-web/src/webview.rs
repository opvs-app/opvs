#[cfg(windows)]
mod imp {
    use std::cell::{Cell, RefCell};
    use std::collections::{HashMap, HashSet};
    use std::fs::{self, File, OpenOptions};
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;

    use anyhow::{bail, Result};
    use serde_json::Value;
    use tracing::{info, warn};
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2,
        ICoreWebView2CompositionController, ICoreWebView2Controller, ICoreWebView2Environment3,
        ICoreWebView2Profile7, ICoreWebView2_13, ICoreWebView2_2, COREWEBVIEW2_KEY_EVENT_KIND,
        COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN, COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN,
        COREWEBVIEW2_MOUSE_EVENT_KIND, COREWEBVIEW2_MOUSE_EVENT_KIND_HORIZONTAL_WHEEL,
        COREWEBVIEW2_MOUSE_EVENT_KIND_LEAVE,
        COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_DOUBLE_CLICK,
        COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_DOWN,
        COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_UP,
        COREWEBVIEW2_MOUSE_EVENT_KIND_MIDDLE_BUTTON_DOWN,
        COREWEBVIEW2_MOUSE_EVENT_KIND_MIDDLE_BUTTON_UP, COREWEBVIEW2_MOUSE_EVENT_KIND_MOVE,
        COREWEBVIEW2_MOUSE_EVENT_KIND_RIGHT_BUTTON_DOWN,
        COREWEBVIEW2_MOUSE_EVENT_KIND_RIGHT_BUTTON_UP, COREWEBVIEW2_MOUSE_EVENT_KIND_WHEEL,
        COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS, COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_CONTROL,
        COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_LEFT_BUTTON,
        COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_MIDDLE_BUTTON,
        COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_NONE,
        COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_RIGHT_BUTTON,
        COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_SHIFT,
        COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_X_BUTTON1,
        COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_X_BUTTON2,
        COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC, COREWEBVIEW2_WEB_RESOURCE_CONTEXT,
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT,
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FONT,
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MEDIA,
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_STYLESHEET,
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_WEBSOCKET,
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_XML_HTTP_REQUEST,
    };
    use webview2_com::{
        take_pwstr, AcceleratorKeyPressedEventHandler,
        AddScriptToExecuteOnDocumentCreatedCompletedHandler,
        ContainsFullScreenElementChangedEventHandler,
        CreateCoreWebView2CompositionControllerCompletedHandler,
        CreateCoreWebView2ControllerCompletedHandler,
        CreateCoreWebView2EnvironmentCompletedHandler, CursorChangedEventHandler,
        NavigationCompletedEventHandler, NavigationStartingEventHandler,
        NewWindowRequestedEventHandler, SourceChangedEventHandler, WebMessageReceivedEventHandler,
        WebResourceRequestedEventHandler,
    };
    use windows::core::{IUnknown, Interface, BOOL, HSTRING, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{HWND, POINT, RECT};
    use windows::Win32::System::Com::IStream;
    use windows::Win32::UI::WindowsAndMessaging::{LoadCursorW, SetCursor};
    use windows::UI::Composition::ContainerVisual;
    use windows_numerics::{Vector2, Vector3};

    use crate::adblock::{BlockDecision, BlockerKind};
    use crate::shield::cdp::{self, CdpSurgeonHandle};
    use crate::shield::resources::{build_document_start_script, build_spa_cosmetic_update_script};
    use crate::shield::NoopKind;
    use crate::{
        is_safe_http_url, WebAppMediaCmd, WebBounds, WebEvent, WebHotkey, WebStore, WebVideoAction,
    };

    const GRABBER_TEMPLATE: &str = include_str!("grabber.js");
    const MAX_PROFILE_SLOTS: usize = 8;
    const MAX_ARMED_FRAME_HOSTS: usize = 12;
    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const IDC_ARROW_ID: u32 = 32512;
    const VK_F7: u32 = 0x76;
    const VK_F12: u32 = 0x7B;

    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(pv_reserved: *const std::ffi::c_void, dw_co_init: u32) -> i32;
    }

    #[link(name = "shlwapi")]
    extern "system" {
        fn SHCreateMemStream(p_init: *const u8, cb_init: u32) -> *mut std::ffi::c_void;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum WebMouseKind {
        Move,
        Leave,
        LeftDown,
        LeftUp,
        LeftDoubleClick,
        RightDown,
        RightUp,
        MiddleDown,
        MiddleUp,
        Wheel(i16),
        HorizontalWheel(i16),
    }

    impl WebMouseKind {
        fn to_wv2(self) -> (COREWEBVIEW2_MOUSE_EVENT_KIND, u32) {
            match self {
                Self::Move => (COREWEBVIEW2_MOUSE_EVENT_KIND_MOVE, 0),
                Self::Leave => (COREWEBVIEW2_MOUSE_EVENT_KIND_LEAVE, 0),
                Self::LeftDown => (COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_DOWN, 0),
                Self::LeftUp => (COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_UP, 0),
                Self::LeftDoubleClick => {
                    (COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_DOUBLE_CLICK, 0)
                }
                Self::RightDown => (COREWEBVIEW2_MOUSE_EVENT_KIND_RIGHT_BUTTON_DOWN, 0),
                Self::RightUp => (COREWEBVIEW2_MOUSE_EVENT_KIND_RIGHT_BUTTON_UP, 0),
                Self::MiddleDown => (COREWEBVIEW2_MOUSE_EVENT_KIND_MIDDLE_BUTTON_DOWN, 0),
                Self::MiddleUp => (COREWEBVIEW2_MOUSE_EVENT_KIND_MIDDLE_BUTTON_UP, 0),
                Self::Wheel(delta) => (COREWEBVIEW2_MOUSE_EVENT_KIND_WHEEL, (delta as i32) as u32),
                Self::HorizontalWheel(delta) => (
                    COREWEBVIEW2_MOUSE_EVENT_KIND_HORIZONTAL_WHEEL,
                    (delta as i32) as u32,
                ),
            }
        }
    }

    fn virtual_keys_from_wparam(wparam: usize) -> COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS {
        let mk = (wparam & 0xFFFF) as u32;
        let mut raw = COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_NONE.0;
        if (mk & 0x0001) != 0 {
            raw |= COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_LEFT_BUTTON.0;
        }
        if (mk & 0x0002) != 0 {
            raw |= COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_RIGHT_BUTTON.0;
        }
        if (mk & 0x0004) != 0 {
            raw |= COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_SHIFT.0;
        }
        if (mk & 0x0008) != 0 {
            raw |= COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_CONTROL.0;
        }
        if (mk & 0x0010) != 0 {
            raw |= COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_MIDDLE_BUTTON.0;
        }
        if (mk & 0x0020) != 0 {
            raw |= COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_X_BUTTON1.0;
        }
        if (mk & 0x0040) != 0 {
            raw |= COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_X_BUTTON2.0;
        }
        COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS(raw)
    }

    fn apply_system_cursor(cursor_id: u32) {
        let id = if cursor_id == 0 {
            IDC_ARROW_ID
        } else {
            cursor_id
        };
        unsafe {
            if let Ok(hcursor) = LoadCursorW(None, PCWSTR(id as usize as *const u16)) {
                SetCursor(Some(hcursor));
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct DocStartKey {
        host: String,
        cosmetic_css: Option<String>,
        procedural_actions: Vec<String>,
        has_scriptlets: bool,
    }

    #[derive(Default)]
    struct DocStartScriptState {
        gen: u64,
        main_host: Option<String>,
        armed: HashMap<String, (DocStartKey, Option<String>)>,
    }

    fn url_host_norm(url: &str) -> String {
        let low = url.trim().to_ascii_lowercase();
        let rest = low.split_once("://").map(|(_, r)| r).unwrap_or(&low);
        let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
        let host = auth
            .rsplit('@')
            .next()
            .unwrap_or(auth)
            .split(':')
            .next()
            .unwrap_or("");
        host.strip_prefix("www.").unwrap_or(host).to_string()
    }

    #[derive(Default)]
    struct ShieldLogBudget {
        host: String,
        blocked: HashSet<String>,
        iframes: HashSet<String>,
        suspects: HashSet<String>,
    }

    impl ShieldLogBudget {
        fn reset_for_host(&mut self, host: &str) {
            if !host.is_empty() && self.host != host {
                self.host = host.to_string();
                self.blocked.clear();
                self.iframes.clear();
                self.suspects.clear();
            }
        }
    }

    fn is_ad_leak_suspect(url_low: &str, res_type: &str) -> bool {
        if url_low.contains("googlevideo.com/")
            || url_low.contains("ytimg.com/")
            || url_low.contains("scdn.co/")
            || url_low.contains("spotifycdn.com/")
        {
            return false;
        }
        let path = url_low.split(['?', '#']).next().unwrap_or(url_low);
        res_type == "media"
            || path.ends_with(".xml")
            || path.ends_with(".m3u8")
            || url_low.contains("vast")
            || url_low.contains("vmap")
            || url_low.contains("preroll")
            || url_low.contains("midroll")
            || url_low.contains("postroll")
            || url_low.contains("/ads/")
            || url_low.contains("/adv")
            || url_low.contains("adserver")
            || url_low.contains("playerjs")
            || url_low.contains("plrjs")
    }

    struct HostInner {
        session_gen: u64,
        initializing: bool,
        composition_visual: Option<ContainerVisual>,
        comp_controller: Option<ICoreWebView2CompositionController>,
        controller: Option<ICoreWebView2Controller>,
        core: Option<ICoreWebView2>,
        cursor_token: Option<i64>,
        cursor_id: Cell<u32>,
        mouse_over: Cell<bool>,
        cdp_surgeon: Option<CdpSurgeonHandle>,
        pending_url: Option<String>,
        bounds: WebBounds,
        visible: bool,
        profile_lock: Option<File>,
        last_duck_mult: f32,
    }

    impl Default for HostInner {
        fn default() -> Self {
            Self {
                session_gen: 0,
                initializing: false,
                composition_visual: None,
                comp_controller: None,
                controller: None,
                core: None,
                cursor_token: None,
                cursor_id: Cell::new(IDC_ARROW_ID),
                mouse_over: Cell::new(false),
                cdp_surgeon: None,
                pending_url: None,
                bounds: WebBounds::default(),
                visible: false,
                profile_lock: None,
                last_duck_mult: 1.0,
            }
        }
    }

    fn fail_init(inner: &Rc<RefCell<HostInner>>, store: &WebStore, my_gen: u64, msg: String) {
        warn!("mod-web: {msg}");
        let comp_vis = {
            let mut st = inner.borrow_mut();
            if st.session_gen == my_gen {
                st.initializing = false;
                st.profile_lock = None;
                st.mouse_over.set(false);
                st.cursor_id.set(IDC_ARROW_ID);
                store.push_event(WebEvent::InitFailed(msg));
                st.composition_visual.clone()
            } else {
                None
            }
        };
        if let Some(vis) = comp_vis.as_ref() {
            let _ = vis.SetIsVisible(false);
        }
    }

    unsafe fn attach_controller_hotkeys(controller: &ICoreWebView2Controller, store: &WebStore) {
        let store_hk = store.clone();
        let accel_handler =
            AcceleratorKeyPressedEventHandler::create(Box::new(move |_sender, args| {
                if let Some(args) = args {
                    let mut kind = COREWEBVIEW2_KEY_EVENT_KIND(0);
                    let mut vk: u32 = 0;
                    let mut lparam: i32 = 0;
                    if args.KeyEventKind(&mut kind).is_ok()
                        && (kind == COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN
                            || kind == COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN)
                        && args.VirtualKey(&mut vk).is_ok()
                    {
                        let _ = args.KeyEventLParam(&mut lparam);
                        let is_repeat = (lparam & 0x4000_0000) != 0;
                        let hotkey = match vk {
                            VK_F12 => Some(WebHotkey::ToggleDebug),
                            VK_F7 => Some(WebHotkey::ToggleControl),
                            _ => None,
                        };
                        if let Some(hk) = hotkey {
                            let _ = args.SetHandled(true);
                            if !is_repeat {
                                store_hk.push_event(WebEvent::Hotkey(hk));
                            }
                        }
                    }
                }
                Ok(())
            }));
        let mut tok: i64 = 0;
        let _ = controller.add_AcceleratorKeyPressed(&accel_handler, &mut tok);
    }

    /// Встраиваемый WebView2-хост (DirectComposition `ICoreWebView2CompositionController`).
    /// Должен использоваться строго на STA UI-потоке владельца HWND.
    pub struct WebViewHost {
        store: WebStore,
        inner: Rc<RefCell<HostInner>>,
    }

    impl WebViewHost {
        pub fn new(store: WebStore) -> Self {
            Self {
                store,
                inner: Rc::new(RefCell::new(HostInner::default())),
            }
        }

        pub fn is_open(&self) -> bool {
            let st = self.inner.borrow();
            (st.controller.is_some() || st.initializing) && st.visible
        }

        pub fn is_loaded(&self) -> bool {
            let st = self.inner.borrow();
            st.controller.is_some() || st.initializing
        }

        pub fn open_url(
            &self,
            parent_hwnd: isize,
            raw_url: &str,
            bounds: WebBounds,
            initially_visible: bool,
        ) -> Result<()> {
            self.open_url_composition(parent_hwnd, None, raw_url, bounds, initially_visible)
        }

        pub fn open_url_composition(
            &self,
            parent_hwnd: isize,
            composition_visual: Option<ContainerVisual>,
            raw_url: &str,
            bounds: WebBounds,
            initially_visible: bool,
        ) -> Result<()> {
            if !self.store.is_active() {
                bail!("Модуль mod-web выключен");
            }
            let url = raw_url.trim();
            if !is_safe_http_url(url) {
                bail!("Некорректный или небезопасный URL");
            }
            if parent_hwnd == 0 {
                bail!("Недействительный HWND главного окна");
            }

            self.store.set_current_url(url);

            let (comp_vis_init, existing_pair, my_gen_opt) = {
                let mut st = self.inner.borrow_mut();
                st.bounds = bounds;
                st.visible = initially_visible;
                if let Some(vis) = composition_visual {
                    st.composition_visual = Some(vis);
                }
                let comp_vis = st.composition_visual.clone();

                if let (Some(ctrl), Some(core)) = (st.controller.clone(), st.core.clone()) {
                    (comp_vis, Some((ctrl, core)), None)
                } else {
                    st.pending_url = Some(url.to_string());
                    if st.initializing {
                        (comp_vis, None, None)
                    } else {
                        st.session_gen = st.session_gen.wrapping_add(1);
                        st.initializing = true;
                        st.last_duck_mult = 1.0;
                        (comp_vis, None, Some(st.session_gen))
                    }
                }
            };

            if let Some(vis) = comp_vis_init.as_ref() {
                let _ = vis.SetIsVisible(initially_visible);
            }
            if let Some((ctrl, core)) = existing_pair {
                unsafe {
                    apply_bounds(&ctrl, comp_vis_init.as_ref(), bounds);
                    let _ = ctrl.SetIsVisible(initially_visible);
                    if let Err(err) = core.Navigate(&HSTRING::from(url)) {
                        warn!("mod-web: ошибка Navigate({url}): {err}");
                    }
                }
                return Ok(());
            }
            let Some(my_gen) = my_gen_opt else {
                return Ok(());
            };

            let (proxy_args, proxy_active) = if self.store.adblock().active_blocker()
                == BlockerKind::Builtin
            {
                self.store.adblock().preload_rules_async();
                match self.store.proxy().ensure_started() {
                    Ok(args) => (args, true),
                    Err(err) => {
                        warn!(
                            "mod-web: не удалось запустить локальный MITM-прокси ({err}), откат на WebResourceRequested"
                        );
                        (Vec::new(), false)
                    }
                }
            } else {
                (Vec::new(), false)
            };

            self.store
                .adblock()
                .apply_early_webview2_args_with_extra(&proxy_args);
            let (profile_dir, lock_file) = acquire_profile_slot(self.store.adblock().data_dir());
            self.inner.borrow_mut().profile_lock = lock_file;
            let profile_str = strip_unc(&profile_dir);
            let use_comp_log = self.inner.borrow().composition_visual.is_some();
            info!(
                profile = %profile_str,
                hwnd = parent_hwnd,
                proxy_active,
                composition = use_comp_log,
                "mod-web: ленивая инициализация встроенного WebView2"
            );

            let (frame_token, bridge_nonce) = self.store.rotate_session_tokens();
            let grabber_js = build_grabber_script(
                &frame_token,
                &bridge_nonce,
                self.store.adblock().active_blocker() == BlockerKind::Builtin,
                &self.store.adblock().whitelisted_hosts(),
            );

            let inner_env = Rc::clone(&self.inner);
            let store_env = self.store.clone();
            let hwnd = HWND(parent_hwnd as *mut std::ffi::c_void);

            let env_handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
                move |err, env_opt| {
                    if inner_env.borrow().session_gen != my_gen {
                        return Ok(());
                    }

                    let Some(env) = env_opt else {
                        fail_init(
                            &inner_env,
                            &store_env,
                            my_gen,
                            format!("Не удалось создать WebView2 Environment ({err:?})"),
                        );
                        return Ok(());
                    };

                    let use_comp = inner_env.borrow().composition_visual.is_some();
                    if use_comp {
                        let Ok(env3) = env.cast::<ICoreWebView2Environment3>() else {
                            fail_init(
                                &inner_env,
                                &store_env,
                                my_gen,
                                "WebView2 не поддерживает ICoreWebView2Environment3".to_string(),
                            );
                            return Ok(());
                        };

                        let inner_ctrl = Rc::clone(&inner_env);
                        let store_ctrl = store_env.clone();
                        let grabber_script = grabber_js.clone();
                        let nonce_expected = bridge_nonce.clone();

                        let comp_handler =
                            CreateCoreWebView2CompositionControllerCompletedHandler::create(
                                Box::new(move |err, comp_opt| {
                                    let Some(comp_ctrl) = comp_opt else {
                                        fail_init(
                                            &inner_ctrl,
                                            &store_ctrl,
                                            my_gen,
                                            format!(
                                                "Не удалось создать WebView2 CompositionController ({err:?})"
                                            ),
                                        );
                                        return Ok(());
                                    };

                                    let Ok(controller) =
                                        comp_ctrl.cast::<ICoreWebView2Controller>()
                                    else {
                                        unsafe {
                                            let _ =
                                                comp_ctrl.SetRootVisualTarget(None::<&IUnknown>);
                                        }
                                        fail_init(
                                            &inner_ctrl,
                                            &store_ctrl,
                                            my_gen,
                                            "CompositionController не приводится к ICoreWebView2Controller"
                                                .to_string(),
                                        );
                                        return Ok(());
                                    };

                                    if inner_ctrl.borrow().session_gen != my_gen {
                                        unsafe {
                                            let _ =
                                                comp_ctrl.SetRootVisualTarget(None::<&IUnknown>);
                                            let _ = controller.Close();
                                        }
                                        return Ok(());
                                    }

                                    let Ok(core) = (unsafe { controller.CoreWebView2() }) else {
                                        unsafe {
                                            let _ =
                                                comp_ctrl.SetRootVisualTarget(None::<&IUnknown>);
                                            let _ = controller.Close();
                                        }
                                        fail_init(
                                            &inner_ctrl,
                                            &store_ctrl,
                                            my_gen,
                                            "CompositionController не вернул CoreWebView2".into(),
                                        );
                                        return Ok(());
                                    };

                                    let visual_unk: Option<IUnknown> = inner_ctrl
                                        .borrow()
                                        .composition_visual
                                        .as_ref()
                                        .and_then(|v| v.cast().ok());
                                    let Some(unk) = visual_unk else {
                                        unsafe {
                                            let _ = controller.Close();
                                        }
                                        fail_init(
                                            &inner_ctrl,
                                            &store_ctrl,
                                            my_gen,
                                            "ContainerVisual не приводится к IUnknown".into(),
                                        );
                                        return Ok(());
                                    };

                                    if let Err(err) = unsafe { comp_ctrl.SetRootVisualTarget(&unk) }
                                    {
                                        unsafe {
                                            let _ = controller.Close();
                                        }
                                        fail_init(
                                            &inner_ctrl,
                                            &store_ctrl,
                                            my_gen,
                                            format!("SetRootVisualTarget failed: {err}"),
                                        );
                                        return Ok(());
                                    }

                                    let cursor_inner = Rc::clone(&inner_ctrl);
                                    let cursor_handler = CursorChangedEventHandler::create(
                                        Box::new(move |sender, _args| {
                                            if let Some(cc) = sender {
                                                let mut cid: u32 = IDC_ARROW_ID;
                                                unsafe {
                                                    if cc.SystemCursorId(&mut cid).is_ok() {
                                                        let should_apply = {
                                                            let guard = cursor_inner.borrow();
                                                            guard.cursor_id.set(cid);
                                                            guard.mouse_over.get()
                                                        };
                                                        if should_apply {
                                                            apply_system_cursor(cid);
                                                        }
                                                    }
                                                }
                                            }
                                            Ok(())
                                        }),
                                    );
                                    let mut cur_tok: i64 = 0;
                                    let cursor_token = unsafe {
                                        comp_ctrl
                                            .add_CursorChanged(&cursor_handler, &mut cur_tok)
                                            .ok()
                                            .map(|_| cur_tok)
                                    };

                                    unsafe {
                                        attach_controller_hotkeys(&controller, &store_ctrl);
                                    }

                                    let mut cdp_handle = unsafe {
                                        configure_core(
                                            &core,
                                            &store_ctrl,
                                            &inner_ctrl,
                                            &grabber_script,
                                            &nonce_expected,
                                            proxy_active,
                                        )
                                    };

                                    let commit = {
                                        let mut st = inner_ctrl.borrow_mut();
                                        if st.session_gen != my_gen {
                                            None
                                        } else {
                                            st.initializing = false;
                                            st.comp_controller = Some(comp_ctrl.clone());
                                            st.controller = Some(controller.clone());
                                            st.core = Some(core.clone());
                                            st.cursor_token = cursor_token;
                                            st.cdp_surgeon = cdp_handle.take();
                                            Some((
                                                st.bounds,
                                                st.visible,
                                                st.pending_url.take(),
                                                st.composition_visual.clone(),
                                            ))
                                        }
                                    };
                                    let Some((bounds, visible, nav_url, comp_vis)) = commit else {
                                        drop(cdp_handle.take());
                                        unsafe {
                                            if let Some(t) = cursor_token {
                                                let _ = comp_ctrl.remove_CursorChanged(t);
                                            }
                                            let _ =
                                                comp_ctrl.SetRootVisualTarget(None::<&IUnknown>);
                                            let _ = controller.Close();
                                        }
                                        return Ok(());
                                    };

                                    if let Some(vis) = comp_vis.as_ref() {
                                        let _ = vis.SetIsVisible(visible);
                                    }
                                    unsafe {
                                        apply_bounds(&controller, comp_vis.as_ref(), bounds);
                                        let _ = controller.SetIsVisible(visible);
                                        if visible {
                                            let _ = controller.MoveFocus(
                                                COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC,
                                            );
                                        }
                                        if let Some(target) = nav_url {
                                            if store_ctrl.adblock().active_blocker()
                                                == BlockerKind::Builtin
                                            {
                                                store_ctrl.adblock().wait_rules_ready(
                                                    std::time::Duration::from_secs(3),
                                                );
                                            }
                                            if let Err(err) = core.Navigate(&HSTRING::from(&target))
                                            {
                                                warn!("mod-web: ошибка Navigate({target}): {err}");
                                            }
                                        }
                                    }

                                    info!("mod-web: WebView2 CompositionController готов");
                                    Ok(())
                                }),
                            );

                        unsafe {
                            if let Err(err) =
                                env3.CreateCoreWebView2CompositionController(hwnd, &comp_handler)
                            {
                                fail_init(
                                    &inner_env,
                                    &store_env,
                                    my_gen,
                                    format!(
                                        "Ошибка CreateCoreWebView2CompositionController: {err}"
                                    ),
                                );
                            }
                        }
                        return Ok(());
                    }

                    // Фолбэк для окружений без composition_visual
                    let inner_ctrl = Rc::clone(&inner_env);
                    let store_ctrl = store_env.clone();
                    let grabber_script = grabber_js.clone();
                    let nonce_expected = bridge_nonce.clone();
                    let ctrl_handler = CreateCoreWebView2ControllerCompletedHandler::create(
                        Box::new(move |err, ctrl_opt| {
                            let Some(controller) = ctrl_opt else {
                                fail_init(
                                    &inner_ctrl,
                                    &store_ctrl,
                                    my_gen,
                                    format!("Не удалось создать WebView2 Controller ({err:?})"),
                                );
                                return Ok(());
                            };
                            if inner_ctrl.borrow().session_gen != my_gen {
                                unsafe {
                                    let _ = controller.Close();
                                }
                                return Ok(());
                            }
                            let Ok(core) = (unsafe { controller.CoreWebView2() }) else {
                                unsafe {
                                    let _ = controller.Close();
                                }
                                fail_init(
                                    &inner_ctrl,
                                    &store_ctrl,
                                    my_gen,
                                    "WebView2 Controller не вернул CoreWebView2".into(),
                                );
                                return Ok(());
                            };
                            unsafe {
                                attach_controller_hotkeys(&controller, &store_ctrl);
                            }
                            let mut cdp_handle = unsafe {
                                configure_core(
                                    &core,
                                    &store_ctrl,
                                    &inner_ctrl,
                                    &grabber_script,
                                    &nonce_expected,
                                    proxy_active,
                                )
                            };
                            let commit = {
                                let mut st = inner_ctrl.borrow_mut();
                                if st.session_gen != my_gen {
                                    None
                                } else {
                                    st.initializing = false;
                                    st.controller = Some(controller.clone());
                                    st.core = Some(core.clone());
                                    st.cdp_surgeon = cdp_handle.take();
                                    Some((st.bounds, st.visible, st.pending_url.take()))
                                }
                            };
                            let Some((bounds, visible, nav_url)) = commit else {
                                drop(cdp_handle.take());
                                unsafe {
                                    let _ = controller.Close();
                                }
                                return Ok(());
                            };
                            unsafe {
                                apply_bounds(&controller, None, bounds);
                                let _ = controller.SetIsVisible(visible);
                                if let Some(target) = nav_url {
                                    if store_ctrl.adblock().active_blocker() == BlockerKind::Builtin
                                    {
                                        store_ctrl
                                            .adblock()
                                            .wait_rules_ready(std::time::Duration::from_secs(3));
                                    }
                                    if let Err(err) = core.Navigate(&HSTRING::from(&target)) {
                                        warn!("mod-web: ошибка Navigate({target}): {err}");
                                    }
                                }
                            }
                            Ok(())
                        }),
                    );
                    unsafe {
                        if let Err(err) = env.CreateCoreWebView2Controller(hwnd, &ctrl_handler) {
                            fail_init(
                                &inner_env,
                                &store_env,
                                my_gen,
                                format!("Ошибка CreateCoreWebView2Controller: {err}"),
                            );
                        }
                    }
                    Ok(())
                },
            ));

            let init_res = unsafe {
                let _ = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED);
                CreateCoreWebView2EnvironmentWithOptions(
                    PCWSTR::null(),
                    &HSTRING::from(profile_str),
                    None,
                    &env_handler,
                )
            };
            if let Err(err) = init_res {
                let mut st = self.inner.borrow_mut();
                if st.session_gen == my_gen {
                    st.initializing = false;
                    st.profile_lock = None;
                }
                bail!("Ошибка запуска WebView2 Runtime: {err}");
            }

            Ok(())
        }

        pub fn set_bounds(&self, bounds: WebBounds) {
            let target = {
                let mut st = self.inner.borrow_mut();
                if st.bounds == bounds {
                    return;
                }
                st.bounds = bounds;
                st.controller
                    .clone()
                    .map(|ctrl| (ctrl, st.composition_visual.clone()))
            };
            if let Some((ctrl, comp_vis)) = target {
                unsafe {
                    apply_bounds(&ctrl, comp_vis.as_ref(), bounds);
                }
            }
        }

        pub fn set_visible(&self, visible: bool) {
            let (comp_vis, ctrl) = {
                let mut st = self.inner.borrow_mut();
                if st.visible == visible {
                    return;
                }
                st.visible = visible;
                if !visible {
                    st.mouse_over.set(false);
                    st.cursor_id.set(IDC_ARROW_ID);
                }
                (st.composition_visual.clone(), st.controller.clone())
            };
            if let Some(vis) = comp_vis.as_ref() {
                let _ = vis.SetIsVisible(visible);
            }
            if let Some(ctrl) = ctrl.as_ref() {
                unsafe {
                    let _ = ctrl.SetIsVisible(visible);
                }
            }
        }

        pub fn notify_parent_window_position_changed(&self) {
            let ctrl = self.inner.borrow().controller.clone();
            if let Some(ctrl) = ctrl.as_ref() {
                unsafe {
                    let _ = ctrl.NotifyParentWindowPositionChanged();
                }
            }
        }

        pub fn focus_web(&self) {
            let ctrl = {
                let st = self.inner.borrow();
                if st.visible {
                    st.controller.clone()
                } else {
                    None
                }
            };
            if let Some(ctrl) = ctrl.as_ref() {
                unsafe {
                    let _ = ctrl.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
                }
            }
        }

        pub fn set_mouse_over(&self, over: bool) {
            let cid = {
                let st = self.inner.borrow();
                st.mouse_over.set(over);
                st.cursor_id.get()
            };
            if over {
                apply_system_cursor(cid);
            }
        }

        pub fn cursor_id(&self) -> u32 {
            self.inner.borrow().cursor_id.get()
        }

        pub fn send_mouse_input(
            &self,
            kind: WebMouseKind,
            wparam: usize,
            client_x: i32,
            client_y: i32,
        ) {
            let (comp, bounds) = {
                let st = self.inner.borrow();
                (st.comp_controller.clone(), st.bounds)
            };
            let Some(comp) = comp.as_ref() else {
                return;
            };
            let (wv_kind, data) = kind.to_wv2();
            let vk = virtual_keys_from_wparam(wparam);
            let pt = POINT {
                x: client_x - bounds.x,
                y: client_y - bounds.y,
            };
            unsafe {
                let _ = comp.SendMouseInput(wv_kind, vk, data, pt);
            }
        }

        /// Полностью выгружает WebView2-контроллер и освобождает RAM/VRAM при возврате в локальный плеер.
        pub fn close_page(&self) {
            self.unload_webview(false);
        }

        pub fn reload(&self) -> bool {
            let core = self.inner.borrow().core.clone();
            if let Some(core) = core.as_ref() {
                return unsafe { core.Reload().is_ok() };
            }
            false
        }

        pub fn apply_video_cmd(&self, action: WebVideoAction, value: f64) -> bool {
            let valid = match action {
                WebVideoAction::Rate => value.is_finite() && (0.25..=4.0).contains(&value),
                _ => value.is_finite() && (-1.0..=86_400.0).contains(&value),
            };
            if !valid {
                return false;
            }
            let Some(token) = self.store.frame_token() else {
                return false;
            };
            let fn_name = format!("__opvs_BroadcastToFrames_{token}");
            let fn_json = serde_json::to_string(&fn_name).unwrap_or_else(|_| "\"\"".to_string());
            let act_json =
                serde_json::to_string(action.as_str()).unwrap_or_else(|_| "\"\"".to_string());
            let js = format!("if(window[{fn_json}]) window[{fn_json}]({act_json}, {value});");
            self.eval_js(&js)
        }

        /// Плавно приглушает (Audio Ducking) все `<video>`/`<audio>` в открытом сайте и его iframe.
        pub fn set_audio_ducking(&self, mult: f32) -> bool {
            let clamped = if mult.is_finite() {
                mult.clamp(0.05, 1.0)
            } else {
                1.0
            };
            {
                let mut st = self.inner.borrow_mut();
                if st.core.is_none() {
                    st.last_duck_mult = 1.0;
                    return false;
                }
                if (st.last_duck_mult - clamped).abs() < 0.005 {
                    return true;
                }
                st.last_duck_mult = clamped;
            }
            let Some(token) = self.store.frame_token() else {
                return false;
            };
            let js = build_ducking_js(&token, clamped);
            self.eval_js(&js)
        }

        /// Пробрасывает команду плеера (Play/Pause/Next/Prev) в активное Web-App (Spotify Web и др.).
        pub fn send_webapp_cmd(&self, cmd: WebAppMediaCmd) -> bool {
            let Some(token) = self.store.frame_token() else {
                return false;
            };
            let fn_name = format!("__opvs_WebAppMediaCmd_{token}");
            let fn_json = serde_json::to_string(&fn_name).unwrap_or_else(|_| "\"\"".to_string());
            let cmd_json =
                serde_json::to_string(cmd.as_str()).unwrap_or_else(|_| "\"\"".to_string());
            let js = format!("if(window[{fn_json}]) window[{fn_json}]({cmd_json});");
            self.eval_js(&js)
        }

        pub fn request_sync_state(&self) -> bool {
            let Some(token) = self.store.frame_token() else {
                return false;
            };
            let fn_name = format!("__opvs_RequestCurrentVideoState_{token}");
            let fn_json = serde_json::to_string(&fn_name).unwrap_or_else(|_| "\"\"".to_string());
            let js = format!("if(window[{fn_json}]) window[{fn_json}]();");
            self.eval_js(&js)
        }

        pub fn mark_not_ad(&self) -> bool {
            let Some(token) = self.store.frame_token() else {
                return false;
            };
            let fn_name = format!("__opvs_MarkNotAd_{token}");
            let fn_json = serde_json::to_string(&fn_name).unwrap_or_else(|_| "\"\"".to_string());
            let js = format!("if(window[{fn_json}]) window[{fn_json}]();");
            self.eval_js(&js)
        }

        pub fn exit_dom_fullscreen(&self) -> bool {
            self.eval_js("if(document.fullscreenElement) document.exitFullscreen().catch(()=>{});")
        }

        pub fn attach_extension_live(&self, ext_path: &str) {
            if self.store.adblock().is_extension_loaded(ext_path) {
                return;
            }
            let core = self.inner.borrow().core.clone();
            let Some(core) = core.as_ref() else {
                return;
            };
            unsafe {
                if let Ok(core13) = core.cast::<ICoreWebView2_13>() {
                    if let Ok(profile) = core13.Profile() {
                        if let Ok(profile7) = profile.cast::<ICoreWebView2Profile7>() {
                            if profile7
                                .AddBrowserExtension(&HSTRING::from(ext_path), None)
                                .is_ok()
                            {
                                self.store
                                    .adblock()
                                    .mark_extension_loaded(ext_path.to_string());
                            }
                        }
                    }
                }
            }
        }

        pub fn shutdown(&self) {
            self.unload_webview(true);
        }

        fn unload_webview(&self, is_shutdown: bool) {
            let (had_runtime, cdp_surgeon, comp_vis, comp_ctrl, cursor_tok, ctrl, profile_lock) = {
                let mut st = self.inner.borrow_mut();
                let active = st.controller.is_some() || st.initializing;
                st.session_gen = st.session_gen.wrapping_add(1);
                st.initializing = false;
                st.visible = false;
                st.mouse_over.set(false);
                st.cursor_id.set(IDC_ARROW_ID);
                st.bounds = WebBounds::default();
                st.pending_url = None;
                st.last_duck_mult = 1.0;
                let cdp = st.cdp_surgeon.take();
                st.core = None;
                let vis = st.composition_visual.take();
                let comp = st.comp_controller.take();
                let tok = st.cursor_token.take();
                let ctrl = st.controller.take();
                let lock = st.profile_lock.take();
                (active, cdp, vis, comp, tok, ctrl, lock)
            };
            drop(cdp_surgeon);
            if let Some(vis) = comp_vis.as_ref() {
                let _ = vis.SetIsVisible(false);
            }
            if let Some(comp) = comp_ctrl.as_ref() {
                if let Some(tok) = cursor_tok {
                    unsafe {
                        let _ = comp.remove_CursorChanged(tok);
                    }
                }
                unsafe {
                    let _ = comp.SetRootVisualTarget(None::<&IUnknown>);
                }
            }
            if let Some(ctrl) = ctrl.as_ref() {
                unsafe {
                    let _ = ctrl.SetIsVisible(false);
                    let _ = ctrl.Close();
                }
            }
            drop(ctrl);
            drop(comp_ctrl);
            drop(comp_vis);
            drop(profile_lock);
            self.store.clear_session();
            if is_shutdown {
                self.store.proxy().shutdown();
            }
            if had_runtime && !is_shutdown {
                info!("mod-web: WebView2 выгружен из памяти (RAM/VRAM освобождены)");
            }
        }

        fn eval_js(&self, js: &str) -> bool {
            let core = self.inner.borrow().core.clone();
            if let Some(core) = core.as_ref() {
                return unsafe { core.ExecuteScript(&HSTRING::from(js), None).is_ok() };
            }
            false
        }
    }

    impl Drop for WebViewHost {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    fn build_ducking_js(token: &str, mult: f32) -> String {
        let fn_name = format!("__opvs_SetDucking_{token}");
        let fn_json = serde_json::to_string(&fn_name).unwrap_or_else(|_| "\"\"".to_string());
        format!("if(window[{fn_json}]) window[{fn_json}]({mult:.3});")
    }

    fn build_noop_headers(content_type: &str, body_len: usize, origin: Option<&str>) -> String {
        let trimmed_ct = content_type.trim();
        let safe_ct = if trimmed_ct.is_empty() || trimmed_ct.contains(['\r', '\n']) {
            "application/octet-stream"
        } else {
            trimmed_ct
        };
        let clean_origin = origin
            .map(str::trim)
            .filter(|o| !o.is_empty() && *o != "null" && !o.contains(['\r', '\n']));
        let mut headers = format!(
            "Content-Type: {safe_ct}\r\nContent-Length: {body_len}\r\nCache-Control: no-store"
        );
        if safe_ct.starts_with("audio/") || safe_ct.starts_with("video/") {
            headers.push_str("\r\nAccept-Ranges: none");
        }
        match clean_origin {
            Some(orig) => {
                headers.push_str(&format!(
                    "\r\nAccess-Control-Allow-Origin: {orig}\r\nAccess-Control-Allow-Credentials: true"
                ));
            }
            None => {
                headers.push_str("\r\nAccess-Control-Allow-Origin: *");
            }
        }
        headers
    }

    unsafe fn bytes_to_istream(bytes: &[u8]) -> Option<IStream> {
        let ptr = if bytes.is_empty() {
            SHCreateMemStream(std::ptr::null(), 0)
        } else {
            SHCreateMemStream(bytes.as_ptr(), bytes.len().min(u32::MAX as usize) as u32)
        };
        if ptr.is_null() {
            None
        } else {
            Some(IStream::from_raw(ptr))
        }
    }

    unsafe fn arm_document_start_shield(
        core: &ICoreWebView2,
        store: &WebStore,
        doc_state: &Rc<RefCell<DocStartScriptState>>,
        target_url: &str,
        is_main_frame: bool,
    ) {
        let host = url_host_norm(target_url);
        if host.is_empty() {
            return;
        }

        let plan = store.adblock().page_shield_plan(target_url);
        let next_key = plan.as_ref().map(|p| DocStartKey {
            host: p.host.clone(),
            cosmetic_css: p.cosmetic_css.clone(),
            procedural_actions: p.procedural_actions.clone(),
            has_scriptlets: p.injected_script.is_some(),
        });

        let mut to_remove: Vec<String> = Vec::new();
        let my_gen = {
            let mut st = doc_state.borrow_mut();

            if is_main_frame && st.main_host.as_deref() != Some(host.as_str()) {
                st.gen = st.gen.wrapping_add(1);
                st.main_host = Some(host.clone());
                for (_, (_, id_opt)) in st.armed.drain() {
                    if let Some(id) = id_opt {
                        to_remove.push(id);
                    }
                }
            }

            match next_key {
                None => {
                    if let Some((_, Some(old_id))) = st.armed.remove(&host) {
                        to_remove.push(old_id);
                    }
                    None
                }
                Some(key) => {
                    if st.armed.get(&host).is_some_and(|(cur, _)| *cur == key)
                        || (!is_main_frame
                            && st.armed.len() >= MAX_ARMED_FRAME_HOSTS
                            && !st.armed.contains_key(&host))
                    {
                        None
                    } else {
                        if let Some((_, Some(old_id))) = st.armed.insert(host.clone(), (key, None))
                        {
                            to_remove.push(old_id);
                        }
                        Some(st.gen)
                    }
                }
            }
        };

        for id in to_remove {
            let _ = core.RemoveScriptToExecuteOnDocumentCreated(&HSTRING::from(&id));
        }

        let Some(my_gen) = my_gen else {
            return;
        };
        let Some(p) = plan.as_ref() else {
            return;
        };
        let Some(js) = build_document_start_script(p) else {
            return;
        };

        if p.injected_script.is_some() {
            store
                .adblock()
                .shield_counters()
                .record_scriptlet_injected();
        }
        info!(
            host = %p.host,
            frame = if is_main_frame { "main" } else { "iframe" },
            css_selectors = p.hide_selector_count,
            procedural = p.procedural_actions.len(),
            scriptlets = p.injected_script.is_some(),
            "OPVS Shield armed document_start rules"
        );

        let state_cb = Rc::clone(doc_state);
        let core_cb = core.clone();
        let host_cb = host;
        let handler = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(
            move |err, script_id: String| {
                if err.is_ok() && !script_id.is_empty() {
                    let keep = {
                        let mut st = state_cb.borrow_mut();
                        if st.gen == my_gen {
                            if let Some(entry) = st.armed.get_mut(&host_cb) {
                                entry.1 = Some(script_id.clone());
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    };
                    if !keep {
                        let _ = core_cb
                            .RemoveScriptToExecuteOnDocumentCreated(&HSTRING::from(&script_id));
                    }
                }
                Ok(())
            },
        ));
        let _ = core.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(&js), &handler);
    }

    unsafe fn apply_spa_shield(core: &ICoreWebView2, store: &WebStore, page_url: &str) {
        let ab = store.adblock();
        let cleanup_enabled =
            ab.active_blocker() == BlockerKind::Builtin && !ab.is_host_whitelisted(page_url);
        if let Some(token) = store.frame_token() {
            let fn_name = format!("__opvs_SetAdCleanup_{token}");
            let fn_json = serde_json::to_string(&fn_name).unwrap_or_else(|_| "\"\"".to_string());
            let js = format!("if(window[{fn_json}]) window[{fn_json}]({cleanup_enabled});");
            let _ = core.ExecuteScript(&HSTRING::from(js), None);
        }
        if let Some(plan) = ab.page_shield_plan(page_url) {
            if let Some(js) = build_spa_cosmetic_update_script(&plan) {
                let _ = core.ExecuteScript(&HSTRING::from(js), None);
            }
        }
    }

    fn strip_unc(path: &Path) -> String {
        let s = path.to_string_lossy().to_string();
        s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
    }

    fn resolve_abs_dir(data_dir: &Path) -> PathBuf {
        if data_dir.is_absolute() {
            data_dir.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(data_dir))
                .unwrap_or_else(|_| data_dir.to_path_buf())
        }
    }

    fn acquire_profile_slot(data_dir: &Path) -> (PathBuf, Option<File>) {
        let base = resolve_abs_dir(data_dir);
        let _ = fs::create_dir_all(&base);

        for slot in 1..=MAX_PROFILE_SLOTS {
            let name = if slot == 1 {
                "webview_profile".to_string()
            } else {
                format!("webview_profile_{slot}")
            };
            let dir = base.join(name);
            let _ = fs::create_dir_all(&dir);
            let lock_path = dir.join(".opvs.lock");
            if let Ok(lock) = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .share_mode(0)
                .open(&lock_path)
            {
                return (dir, Some(lock));
            }
        }

        let fallback = base.join(format!("webview_profile_{}", std::process::id()));
        let _ = fs::create_dir_all(&fallback);
        (fallback, None)
    }

    fn build_grabber_script(
        frame_token: &str,
        bridge_nonce: &str,
        shield_builtin: bool,
        whitelisted_hosts: &[String],
    ) -> String {
        let wl_json = serde_json::to_string(whitelisted_hosts).unwrap_or_else(|_| "[]".to_string());
        GRABBER_TEMPLATE
            .replace("__OPVS_FRAME_TOKEN__", frame_token)
            .replace("__OPVS_BRIDGE_NONCE__", bridge_nonce)
            .replace(
                "__OPVS_SHIELD_BUILTIN__",
                if shield_builtin { "true" } else { "false" },
            )
            .replace("__OPVS_WHITELIST_JSON__", &wl_json)
    }

    fn map_resource_context(ctx: COREWEBVIEW2_WEB_RESOURCE_CONTEXT) -> &'static str {
        match ctx {
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT => "document",
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_STYLESHEET => "stylesheet",
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE => "image",
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MEDIA => "media",
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FONT => "font",
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT => "script",
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_XML_HTTP_REQUEST => "xmlhttprequest",
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH => "fetch",
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_WEBSOCKET => "websocket",
            _ => "other",
        }
    }

    fn resolve_resource_type(ctx_type: &'static str, sec_fetch_dest: Option<&str>) -> &'static str {
        if let Some(dest) = sec_fetch_dest.map(str::trim) {
            if dest.eq_ignore_ascii_case("iframe") || dest.eq_ignore_ascii_case("frame") {
                return "subdocument";
            }
            if ctx_type == "other" {
                if dest.eq_ignore_ascii_case("script")
                    || dest.eq_ignore_ascii_case("worker")
                    || dest.eq_ignore_ascii_case("sharedworker")
                    || dest.eq_ignore_ascii_case("serviceworker")
                {
                    return "script";
                }
                if dest.eq_ignore_ascii_case("image") {
                    return "image";
                }
                if dest.eq_ignore_ascii_case("audio") || dest.eq_ignore_ascii_case("video") {
                    return "media";
                }
                if dest.eq_ignore_ascii_case("style") {
                    return "stylesheet";
                }
                if dest.eq_ignore_ascii_case("object") || dest.eq_ignore_ascii_case("embed") {
                    return "object";
                }
            }
        }
        ctx_type
    }

    unsafe fn apply_bounds(
        controller: &ICoreWebView2Controller,
        comp_visual: Option<&ContainerVisual>,
        bounds: WebBounds,
    ) {
        let w = bounds.width.max(1);
        let h = bounds.height.max(1);
        if let Some(vis) = comp_visual {
            let _ = vis.SetOffset(Vector3 {
                X: bounds.x as f32,
                Y: bounds.y as f32,
                Z: 0.0,
            });
            let _ = vis.SetSize(Vector2 {
                X: w as f32,
                Y: h as f32,
            });
        }
        let rect = RECT {
            left: bounds.x,
            top: bounds.y,
            right: bounds.x.saturating_add(w),
            bottom: bounds.y.saturating_add(h),
        };
        let _ = controller.SetBounds(rect);
    }

    unsafe fn configure_core(
        core: &ICoreWebView2,
        store: &WebStore,
        inner: &Rc<RefCell<HostInner>>,
        grabber_js: &str,
        nonce_expected: &str,
        proxy_active: bool,
    ) -> Option<CdpSurgeonHandle> {
        if let Ok(settings) = core.Settings() {
            let _ = settings.SetIsWebMessageEnabled(true);
        }

        let _ = core.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(grabber_js), None);
        let doc_start_state = Rc::new(RefCell::new(DocStartScriptState::default()));
        let log_budget = Rc::new(RefCell::new(ShieldLogBudget::default()));

        if let Some(ext_path) = store.adblock().active_extension_path() {
            if !store.adblock().is_extension_loaded(&ext_path) {
                if let Ok(core13) = core.cast::<ICoreWebView2_13>() {
                    if let Ok(profile) = core13.Profile() {
                        if let Ok(profile7) = profile.cast::<ICoreWebView2Profile7>() {
                            if profile7
                                .AddBrowserExtension(&HSTRING::from(&ext_path), None)
                                .is_ok()
                            {
                                store.adblock().mark_extension_loaded(ext_path);
                            }
                        }
                    }
                }
            }
        }

        let cdp_handle = if !proxy_active {
            cdp::attach(core, store)
        } else {
            None
        };

        if !proxy_active {
            let _ = core.AddWebResourceRequestedFilter(
                &HSTRING::from("*"),
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
            );

            if let Ok(core2) = core.cast::<ICoreWebView2_2>() {
                if let Ok(env) = core2.Environment() {
                    let store_res = store.clone();
                    let log_res = Rc::clone(&log_budget);
                    let res_handler = WebResourceRequestedEventHandler::create(Box::new(
                        move |_sender, args| {
                            if let Some(args) = args {
                                let mut ctx = COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL;
                                let _ = args.ResourceContext(&mut ctx);
                                let ctx_type = map_resource_context(ctx);

                                if let Ok(req) = args.Request() {
                                    let mut uri = PWSTR::null();
                                    if req.Uri(&mut uri).is_ok() {
                                        let url_str = take_pwstr(uri);
                                        let mut method_raw = PWSTR::null();
                                        let method_str = if req.Method(&mut method_raw).is_ok() {
                                            take_pwstr(method_raw)
                                        } else {
                                            "GET".to_string()
                                        };

                                        let mut source_url = String::new();
                                        let mut origin_opt: Option<String> = None;
                                        let mut fetch_dest_opt: Option<String> = None;
                                        if let Ok(hdrs) = req.Headers() {
                                            let mut ref_raw = PWSTR::null();
                                            if hdrs
                                                .GetHeader(&HSTRING::from("Referer"), &mut ref_raw)
                                                .is_ok()
                                            {
                                                source_url = take_pwstr(ref_raw);
                                            }
                                            let mut orig_raw = PWSTR::null();
                                            if hdrs
                                                .GetHeader(&HSTRING::from("Origin"), &mut orig_raw)
                                                .is_ok()
                                            {
                                                let orig = take_pwstr(orig_raw);
                                                if !orig.is_empty() {
                                                    origin_opt = Some(orig);
                                                }
                                            }
                                            let mut dest_raw = PWSTR::null();
                                            if hdrs
                                                .GetHeader(
                                                    &HSTRING::from("Sec-Fetch-Dest"),
                                                    &mut dest_raw,
                                                )
                                                .is_ok()
                                            {
                                                let dest = take_pwstr(dest_raw);
                                                if !dest.is_empty() {
                                                    fetch_dest_opt = Some(dest);
                                                }
                                            }
                                        }
                                        let res_type = resolve_resource_type(
                                            ctx_type,
                                            fetch_dest_opt.as_deref(),
                                        );
                                        if source_url.is_empty() {
                                            source_url = store_res
                                                .current_url()
                                                .unwrap_or_else(|| url_str.clone());
                                        }

                                        let ab = store_res.adblock();
                                        let synthetic: Option<(i32, &str, String, Vec<u8>)> =
                                            match ab.evaluate_request(
                                                &url_str,
                                                &source_url,
                                                res_type,
                                                &method_str,
                                            ) {
                                                BlockDecision::Allow => {
                                                    let url_low = url_str.to_ascii_lowercase();
                                                    if is_ad_leak_suspect(&url_low, res_type) {
                                                        let short_url: String =
                                                            url_str.chars().take(110).collect();
                                                        let mut budget = log_res.borrow_mut();
                                                        if budget.suspects.len() < 15
                                                            && budget
                                                                .suspects
                                                                .insert(short_url.clone())
                                                        {
                                                            info!(
                                                                res_type,
                                                                src_host = %url_host_norm(&source_url),
                                                                url = %short_url,
                                                                "OPVS Shield allowed suspect"
                                                            );
                                                        }
                                                    }
                                                    None
                                                }
                                                BlockDecision::Redirect(payload) => {
                                                    ab.inc_blocked_count();
                                                    ab.shield_counters().record_redirect();
                                                    let short_url: String = url_str
                                                        .split('?')
                                                        .next()
                                                        .unwrap_or(&url_str)
                                                        .chars()
                                                        .take(96)
                                                        .collect();
                                                    let mut budget = log_res.borrow_mut();
                                                    if budget.blocked.len() < 25
                                                        && budget.blocked.insert(short_url.clone())
                                                    {
                                                        info!(
                                                            res_type,
                                                            mime = %payload.content_type,
                                                            url = %short_url,
                                                            "OPVS Shield redirect"
                                                        );
                                                    }
                                                    Some((
                                                        200,
                                                        "OK",
                                                        payload.content_type,
                                                        payload.body,
                                                    ))
                                                }
                                                BlockDecision::ReplaceNoop(kind) => {
                                                    ab.inc_blocked_count();
                                                    ab.shield_counters().record_noop();
                                                    let short_url: String = url_str
                                                        .split('?')
                                                        .next()
                                                        .unwrap_or(&url_str)
                                                        .chars()
                                                        .take(96)
                                                        .collect();
                                                    if kind == NoopKind::MediaMp4 {
                                                        info!(
                                                            res_type,
                                                            url = %short_url,
                                                            "OPVS Shield replaced ad media with noop-1s.mp4"
                                                        );
                                                    } else {
                                                        let mut budget = log_res.borrow_mut();
                                                        if budget.blocked.len() < 25
                                                            && budget
                                                                .blocked
                                                                .insert(short_url.clone())
                                                        {
                                                            info!(
                                                                res_type,
                                                                kind = ?kind,
                                                                url = %short_url,
                                                                "OPVS Shield noop"
                                                            );
                                                        }
                                                    }
                                                    let noop = kind.response();
                                                    Some((
                                                        noop.status,
                                                        noop.reason,
                                                        noop.content_type.to_string(),
                                                        noop.body.to_vec(),
                                                    ))
                                                }
                                            };

                                        if let Some((status, reason, content_type, body)) =
                                            synthetic
                                        {
                                            let headers = build_noop_headers(
                                                &content_type,
                                                body.len(),
                                                origin_opt.as_deref(),
                                            );
                                            let stream_opt = if body.is_empty() {
                                                None
                                            } else {
                                                bytes_to_istream(&body)
                                            };
                                            let resp_res = match stream_opt.as_ref() {
                                                Some(stream) => env.CreateWebResourceResponse(
                                                    stream,
                                                    status,
                                                    &HSTRING::from(reason),
                                                    &HSTRING::from(headers),
                                                ),
                                                None => env.CreateWebResourceResponse(
                                                    None,
                                                    status,
                                                    &HSTRING::from(reason),
                                                    &HSTRING::from(headers),
                                                ),
                                            };
                                            if let Ok(resp) = resp_res {
                                                let _ = args.SetResponse(&resp);
                                            }
                                        }
                                    }
                                }
                            }
                            Ok(())
                        },
                    ));
                    let mut tok = std::mem::zeroed();
                    let _ = core.add_WebResourceRequested(&res_handler, &mut tok);
                }
            }
        }

        let store_src = store.clone();
        let src_handler = SourceChangedEventHandler::create(Box::new(move |sender, _args| {
            if let Some(core_ref) = sender {
                let mut uri = PWSTR::null();
                if core_ref.Source(&mut uri).is_ok() {
                    let page_url = take_pwstr(uri);
                    if is_safe_http_url(&page_url) {
                        if store_src.update_navigation(&page_url, None) {
                            store_src.push_event(WebEvent::UrlChanged {
                                url: page_url.clone(),
                                title: String::new(),
                            });
                        }
                        apply_spa_shield(&core_ref, &store_src, &page_url);
                    }
                }
            }
            Ok(())
        }));
        let mut src_tok = std::mem::zeroed();
        let _ = core.add_SourceChanged(&src_handler, &mut src_tok);

        let store_cos = store.clone();
        let inner_cos = Rc::clone(inner);
        let nav_done_handler =
            NavigationCompletedEventHandler::create(Box::new(move |sender, _args| {
                if let Some(core_ref) = sender {
                    let mut uri = PWSTR::null();
                    if core_ref.Source(&mut uri).is_ok() {
                        let page_url = take_pwstr(uri);
                        if is_safe_http_url(&page_url) {
                            if store_cos.update_navigation(&page_url, None) {
                                store_cos.push_event(WebEvent::UrlChanged {
                                    url: page_url.clone(),
                                    title: String::new(),
                                });
                            }
                            apply_spa_shield(&core_ref, &store_cos, &page_url);
                            let duck = inner_cos.borrow().last_duck_mult;
                            if duck < 0.995 {
                                if let Some(tok) = store_cos.frame_token() {
                                    let js = build_ducking_js(&tok, duck);
                                    let _ = core_ref.ExecuteScript(&HSTRING::from(js), None);
                                }
                            }
                        }
                    }
                }
                Ok(())
            }));
        let mut nav_done_tok = std::mem::zeroed();
        let _ = core.add_NavigationCompleted(&nav_done_handler, &mut nav_done_tok);

        let adblock_pop = store.adblock().clone();
        let popup_handler =
            NewWindowRequestedEventHandler::create(Box::new(move |_sender, args| {
                if let Some(args) = args {
                    let _ = args.SetHandled(true);
                    adblock_pop.inc_blocked_count();
                }
                Ok(())
            }));
        let mut popup_tok = std::mem::zeroed();
        let _ = core.add_NewWindowRequested(&popup_handler, &mut popup_tok);

        let store_nav = store.clone();
        let doc_state_nav = Rc::clone(&doc_start_state);
        let log_nav = Rc::clone(&log_budget);
        let nav_handler = NavigationStartingEventHandler::create(Box::new(move |sender, args| {
            if let Some(args) = args {
                let mut uri = PWSTR::null();
                if args.Uri(&mut uri).is_ok() {
                    let s = take_pwstr(uri);
                    if !(s.starts_with("about:") || is_safe_http_url(&s)) {
                        let _ = args.SetCancel(true);
                    } else if is_safe_http_url(&s) {
                        log_nav.borrow_mut().reset_for_host(&url_host_norm(&s));
                        if let Some(core_ref) = sender {
                            arm_document_start_shield(
                                &core_ref,
                                &store_nav,
                                &doc_state_nav,
                                &s,
                                true,
                            );
                        }
                    }
                }
            }
            Ok(())
        }));
        let mut nav_tok = std::mem::zeroed();
        let _ = core.add_NavigationStarting(&nav_handler, &mut nav_tok);

        let store_frame_nav = store.clone();
        let doc_state_frame = Rc::clone(&doc_start_state);
        let log_frame = Rc::clone(&log_budget);
        let frame_nav_handler =
            NavigationStartingEventHandler::create(Box::new(move |sender, args| {
                if let Some(args) = args {
                    let mut uri = PWSTR::null();
                    if args.Uri(&mut uri).is_ok() {
                        let s = take_pwstr(uri);
                        if is_safe_http_url(&s) {
                            let source_url =
                                store_frame_nav.current_url().unwrap_or_else(|| s.clone());
                            let ab = store_frame_nav.adblock();
                            match ab.evaluate_request(&s, &source_url, "subdocument", "GET") {
                                BlockDecision::Allow => {
                                    if let Some(core_ref) = sender {
                                        arm_document_start_shield(
                                            &core_ref,
                                            &store_frame_nav,
                                            &doc_state_frame,
                                            &s,
                                            false,
                                        );
                                    }
                                }
                                BlockDecision::ReplaceNoop(_) => {
                                    let _ = args.SetCancel(true);
                                    ab.inc_blocked_count();
                                    ab.shield_counters().record_noop();
                                    let short_url: String = s
                                        .split('?')
                                        .next()
                                        .unwrap_or(&s)
                                        .chars()
                                        .take(96)
                                        .collect();
                                    let mut budget = log_frame.borrow_mut();
                                    if budget.iframes.len() < 20
                                        && budget.iframes.insert(short_url.clone())
                                    {
                                        info!(
                                            url = %short_url,
                                            "OPVS Shield blocked ad iframe (subdocument)"
                                        );
                                    }
                                }
                                BlockDecision::Redirect(_) => {}
                            }
                        }
                    }
                }
                Ok(())
            }));
        let mut frame_nav_tok = std::mem::zeroed();
        let _ = core.add_FrameNavigationStarting(&frame_nav_handler, &mut frame_nav_tok);

        let store_msg = store.clone();
        let nonce_msg = nonce_expected.to_string();
        let msg_handler = WebMessageReceivedEventHandler::create(Box::new(move |_sender, args| {
            if let Some(args) = args {
                let mut raw = PWSTR::null();
                if args.TryGetWebMessageAsString(&mut raw).is_ok() {
                    let text = take_pwstr(raw);
                    handle_bridge_message(&store_msg, &nonce_msg, &text);
                }
            }
            Ok(())
        }));
        let mut msg_tok = std::mem::zeroed();
        let _ = core.add_WebMessageReceived(&msg_handler, &mut msg_tok);

        let store_fs = store.clone();
        let fs_handler =
            ContainsFullScreenElementChangedEventHandler::create(Box::new(move |sender, _args| {
                if let Some(core_ref) = sender {
                    let mut is_full = BOOL(0);
                    if core_ref.ContainsFullScreenElement(&mut is_full).is_ok() {
                        let fs = is_full.as_bool();
                        store_fs.set_fullscreen(fs);
                        store_fs.push_event(WebEvent::FullscreenChanged(fs));
                    }
                }
                Ok(())
            }));
        let mut fs_tok = std::mem::zeroed();
        let _ = core.add_ContainsFullScreenElementChanged(&fs_handler, &mut fs_tok);

        cdp_handle
    }

    fn handle_bridge_message(store: &WebStore, expected_nonce: &str, raw: &str) {
        let Ok(val) = serde_json::from_str::<Value>(raw) else {
            return;
        };
        if !val
            .get("__opvs_bridge")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            return;
        }
        let nonce = val.get("nonce").and_then(|v| v.as_str()).unwrap_or("");
        if expected_nonce.is_empty() || nonce != expected_nonce {
            return;
        }

        let msg_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match msg_type {
            "url_changed" => {
                let url = val.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
                if !is_safe_http_url(url) {
                    return;
                }
                let title: String = val
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .chars()
                    .take(120)
                    .collect();
                let prev_title = store.snapshot().page_title;
                let title_opt = if title.is_empty() {
                    None
                } else {
                    Some(title.as_str())
                };
                let url_changed = store.update_navigation(url, title_opt);
                let title_changed =
                    !title.is_empty() && prev_title.as_deref() != Some(title.as_str());
                if url_changed || title_changed {
                    store.push_event(WebEvent::UrlChanged {
                        url: url.to_string(),
                        title,
                    });
                }
            }
            "video_grabbed" => {
                let count = val.get("count").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
                store.set_video_grabbed(true);
                store.push_event(WebEvent::VideoGrabbed { count });
            }
            "video_event" => {
                let action_raw = val.get("action").and_then(|v| v.as_str()).unwrap_or("");
                let Some(action) = WebVideoAction::parse(action_raw) else {
                    return;
                };
                let value = val.get("time").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let valid = match action {
                    WebVideoAction::Rate => value.is_finite() && (0.25..=4.0).contains(&value),
                    _ => value.is_finite() && (-1.0..=86_400.0).contains(&value),
                };
                if !valid {
                    return;
                }
                store.set_video_grabbed(true);
                store.push_event(WebEvent::VideoEvent { action, value });
            }
            "video_progress" => {
                let raw_url = val.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
                let url = if is_safe_http_url(raw_url) {
                    raw_url.to_string()
                } else if let Some(cur) = store.current_url() {
                    cur
                } else {
                    return;
                };
                let title: String = val
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .chars()
                    .take(160)
                    .collect();
                let position = val.get("pos").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let duration = val.get("dur").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let paused = val.get("paused").and_then(|v| v.as_bool()).unwrap_or(false);
                let player_host: String = val
                    .get("player_host")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
                    .chars()
                    .take(120)
                    .collect();
                if !position.is_finite()
                    || !duration.is_finite()
                    || position < 0.0
                    || duration <= 0.0
                    || duration > 86_400.0
                {
                    return;
                }
                store.push_event(WebEvent::VideoProgress {
                    url,
                    title,
                    position,
                    duration,
                    paused,
                    player_host,
                });
            }
            "media_meta" => {
                let title = val
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let artist = val
                    .get("artist")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let playing = val
                    .get("playing")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if !title.is_empty() {
                    store.push_event(WebEvent::MediaMeta {
                        title,
                        artist,
                        playing,
                    });
                }
            }
            "shield_spotify_ws" => {
                let count = val.get("count").and_then(|v| v.as_u64()).unwrap_or(1) as usize;
                let ab = store.adblock();
                ab.inc_blocked_count();
                ab.shield_counters().record_spotify_skipped(count);
                info!(
                    rewired = count,
                    "OPVS Shield patched Spotify dealer WebSocket state_machine"
                );
            }
            "exit_fullscreen" => {
                store.set_fullscreen(false);
                store.push_event(WebEvent::ExitFullscreenRequested);
            }
            _ => {}
        }
    }

    #[cfg(test)]
    mod tests {
        use super::{acquire_profile_slot, build_noop_headers, resolve_resource_type};

        #[test]
        fn resolve_resource_type_maps_iframe_and_worker_via_sec_fetch_dest() {
            assert_eq!(
                resolve_resource_type("document", Some("iframe")),
                "subdocument"
            );
            assert_eq!(
                resolve_resource_type("document", Some("frame")),
                "subdocument"
            );
            assert_eq!(
                resolve_resource_type("document", Some("document")),
                "document"
            );
            assert_eq!(resolve_resource_type("document", None), "document");
            assert_eq!(resolve_resource_type("other", Some("worker")), "script");
            assert_eq!(resolve_resource_type("other", Some("video")), "media");
        }

        #[test]
        fn noop_headers_preserve_origin_credentials_and_prevent_crlf_injection() {
            let with_orig = build_noop_headers(
                "application/json; charset=utf-8",
                2,
                Some("https://open.spotify.com"),
            );
            assert!(with_orig.contains("Content-Length: 2"));
            assert!(with_orig.contains("Access-Control-Allow-Origin: https://open.spotify.com"));
            assert!(with_orig.contains("Access-Control-Allow-Credentials: true"));

            let audio = build_noop_headers("audio/mpeg", 416, Some("https://open.spotify.com"));
            assert!(audio.contains("Content-Length: 416"));
            assert!(audio.contains("Accept-Ranges: none"));

            let video = build_noop_headers("video/mp4", 2600, Some("https://open.spotify.com"));
            assert!(video.contains("Content-Length: 2600"));
            assert!(video.contains("Accept-Ranges: none"));

            let wildcard = build_noop_headers("application/javascript; charset=utf-8", 24, None);
            assert!(wildcard.contains("Access-Control-Allow-Origin: *"));
            assert!(!wildcard.contains("Allow-Credentials"));

            let dirty = build_noop_headers("text/plain", 0, Some("https://evil.com\r\nX-Bad: 1"));
            assert!(dirty.contains("Access-Control-Allow-Origin: *"));
            assert!(!dirty.contains("X-Bad"));

            let dirty_ct = build_noop_headers("text/plain\r\nX-Inject: 1", 0, None);
            assert!(dirty_ct.contains("Content-Type: application/octet-stream"));
            assert!(!dirty_ct.contains("X-Inject"));
        }

        #[test]
        fn profile_slot_isolates_second_instance_and_reuses_after_drop() {
            let base = std::env::temp_dir().join(format!(
                "opvs_wv_slot_{}_{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.subsec_nanos())
                    .unwrap_or(0)
            ));
            let _ = std::fs::create_dir_all(&base);

            let (slot1, lock1) = acquire_profile_slot(&base);
            assert!(lock1.is_some());
            assert!(slot1.ends_with("webview_profile"));

            let (slot2, lock2) = acquire_profile_slot(&base);
            assert!(lock2.is_some());
            assert_ne!(slot1, slot2);
            assert!(slot2.ends_with("webview_profile_2"));

            drop(lock1);
            drop(lock2);

            let (slot3, lock3) = acquire_profile_slot(&base);
            assert!(lock3.is_some());
            assert_eq!(slot3, slot1);

            drop(lock3);
            let _ = std::fs::remove_dir_all(&base);
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use anyhow::{bail, Result};

    use crate::{WebAppMediaCmd, WebBounds, WebStore, WebVideoAction};

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum WebMouseKind {
        Move,
        Leave,
        LeftDown,
        LeftUp,
        LeftDoubleClick,
        RightDown,
        RightUp,
        MiddleDown,
        MiddleUp,
        Wheel(i16),
        HorizontalWheel(i16),
    }

    pub struct WebViewHost {
        store: WebStore,
    }

    impl WebViewHost {
        pub fn new(store: WebStore) -> Self {
            Self { store }
        }

        pub fn is_open(&self) -> bool {
            false
        }

        pub fn is_loaded(&self) -> bool {
            false
        }

        pub fn open_url(
            &self,
            _parent_hwnd: isize,
            _raw_url: &str,
            _bounds: WebBounds,
            _initially_visible: bool,
        ) -> Result<()> {
            bail!("Встроенный WebView2 поддерживается только на Windows")
        }

        pub fn set_bounds(&self, _bounds: WebBounds) {}
        pub fn set_visible(&self, _visible: bool) {}
        pub fn notify_parent_window_position_changed(&self) {}
        pub fn focus_web(&self) {}
        pub fn set_mouse_over(&self, _over: bool) {}
        pub fn cursor_id(&self) -> u32 {
            0
        }
        pub fn send_mouse_input(
            &self,
            _kind: WebMouseKind,
            _wparam: usize,
            _client_x: i32,
            _client_y: i32,
        ) {
        }
        pub fn close_page(&self) {}
        pub fn reload(&self) -> bool {
            false
        }
        pub fn apply_video_cmd(&self, _action: WebVideoAction, _value: f64) -> bool {
            false
        }
        pub fn set_audio_ducking(&self, _mult: f32) -> bool {
            false
        }
        pub fn send_webapp_cmd(&self, _cmd: WebAppMediaCmd) -> bool {
            false
        }
        pub fn request_sync_state(&self) -> bool {
            false
        }
        pub fn mark_not_ad(&self) -> bool {
            false
        }
        pub fn exit_dom_fullscreen(&self) -> bool {
            false
        }
        pub fn attach_extension_live(&self, _ext_path: &str) {}
        pub fn shutdown(&self) {
            self.store.proxy().shutdown();
        }
    }
}

pub use imp::{WebMouseKind, WebViewHost};
