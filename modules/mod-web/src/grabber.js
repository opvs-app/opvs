(function () {
  const TOKEN = "__OPVS_FRAME_TOKEN__";
  const BRIDGE_NONCE = "__OPVS_BRIDGE_NONCE__";
  const HOOK_KEY = "__opvs_FrameHooked_" + TOKEN;

  function defHidden(name, val) {
    try {
      Object.defineProperty(window, name, {
        value: val,
        enumerable: false,
        writable: false,
        configurable: false,
      });
    } catch (e) {}
  }

  if (window[HOOK_KEY]) return;
  defHidden(HOOK_KEY, true);

  function postBridge(obj) {
    try {
      if (window === window.top && window.chrome && window.chrome.webview) {
        obj.__opvs_bridge = true;
        obj.nonce = BRIDGE_NONCE;
        window.chrome.webview.postMessage(JSON.stringify(obj));
      }
    } catch (e) {}
  }

  const HOST = (location.hostname || "").toLowerCase();
  const IS_YT = HOST === "youtube.com" || HOST.endsWith(".youtube.com");
  const IS_YTMUSIC = HOST.includes("music.youtube.com");
  const IS_SPOTIFY = HOST.includes("open.spotify.com");
  const IS_SOUNDCLOUD = HOST.includes("soundcloud.com");
  const IS_NETFLIX = HOST === "netflix.com" || HOST.endsWith(".netflix.com");
  const IS_TWITCH = HOST === "twitch.tv" || HOST.endsWith(".twitch.tv");
  const IS_WEBAPP = IS_SPOTIFY || IS_YTMUSIC || IS_SOUNDCLOUD;

  const SHIELD_BUILTIN = __OPVS_SHIELD_BUILTIN__;
  const INITIAL_WHITELIST = __OPVS_WHITELIST_JSON__;
  function hostMatchesDomain(host, dom) {
    return (
      host === dom || (host.length > dom.length && host.endsWith("." + dom))
    );
  }
  let adCleanupEnabled =
    SHIELD_BUILTIN &&
    !INITIAL_WHITELIST.some((d) => hostMatchesDomain(HOST, d));
  const shadowRoots = new Set();
  let expectEcho = null;
  let expectRateEcho = null;
  let lastSeekReport = 0;
  let lastProgressReport = 0;
  let hookedVideoCount = 0;
  let adSkipCount = 0;
  let wsPatchedCount = 0;
  let scanTick = 0;
  let currentDuckMult = 1.0;
  let lastHrefNoHash = String(location.href || "").split("#")[0];
  let lastGrabbedHref = "";
  let navAutoplaySuppressUntil = Date.now() + 5000;
  let navPauseSuppressUntil = Date.now() + 1800;

  // -------------------------------------------------------------------------
  // 0. OPVS Shield: хирургический патчер dealer WebSocket (строго open.spotify.com)
  //    CDP Fetch переписывает HTTP-ответы, а push-сообщения replace_state идут по WS.
  // -------------------------------------------------------------------------
  if (
    window === window.top &&
    IS_SPOTIFY &&
    typeof window.WebSocket === "function"
  ) {
    const MAX_WS_JSON_LEN = 4 * 1024 * 1024;
    const MAX_WS_DEPTH = 24;
    const OrigWS = window.WebSocket;
    const origAddListener = OrigWS.prototype.addEventListener;
    const origRemoveListener = OrigWS.prototype.removeEventListener;
    const origOnMessageDesc = Object.getOwnPropertyDescriptor(
      OrigWS.prototype,
      "onmessage",
    );
    const patchedEventCache = new WeakMap();

    function isSpotifyDealerUrl(rawUrl) {
      try {
        const u = new URL(String(rawUrl || ""), location.href);
        const h = (u.hostname || "").toLowerCase();
        return (
          (h === "spotify.com" || h.endsWith(".spotify.com")) &&
          h.includes("dealer")
        );
      } catch (e) {
        return false;
      }
    }

    function isSpotifyAdUri(raw) {
      if (typeof raw !== "string") return false;
      const low = raw.trim().toLowerCase();
      return low.startsWith("spotify:ad:") || low.includes(":ad:");
    }

    function isSpotifyAdTrack(track) {
      if (!track || typeof track !== "object") return false;
      if (isSpotifyAdUri(track.uri)) return true;

      const ct =
        typeof track.content_type === "string"
          ? track.content_type.toLowerCase()
          : "";
      if (ct === "ad" || ct === "advertisement") return true;

      const tp = typeof track.type === "string" ? track.type.toLowerCase() : "";
      if (tp === "ad" || tp === "advertisement") return true;

      const prov =
        typeof track.provider === "string" ? track.provider.toLowerCase() : "";
      if (prov === "ad") return true;

      const meta = track.metadata;
      if (meta && typeof meta === "object") {
        if (isSpotifyAdUri(meta.uri) || isSpotifyAdUri(meta.context_uri))
          return true;
        if (
          typeof meta.uri_type === "string" &&
          meta.uri_type.toLowerCase() === "ad"
        )
          return true;
        if (
          typeof meta.media_type === "string" &&
          meta.media_type.toLowerCase() === "ad"
        )
          return true;
        if (meta.is_advertisement === true) return true;
        if (
          typeof meta.is_advertisement === "string" &&
          meta.is_advertisement.toLowerCase() === "true"
        )
          return true;
        if (
          typeof meta.advertiser === "string" &&
          meta.advertiser.trim() !== ""
        )
          return true;
      }
      return false;
    }

    function isSpotifyAdState(state, adTrackIndices) {
      if (!state || typeof state !== "object") return false;
      if (typeof state.track === "number" && adTrackIndices.has(state.track))
        return true;
      if (isSpotifyAdUri(state.track_uri) || isSpotifyAdUri(state.uri))
        return true;
      return false;
    }

    function getTransitionTarget(state, key) {
      const t = state && state.transitions && state.transitions[key];
      if (
        t &&
        typeof t.state_index === "number" &&
        Number.isInteger(t.state_index) &&
        t.state_index >= 0
      ) {
        return t.state_index;
      }
      return null;
    }

    function followAdEdgesToClean(states, adFlags, start) {
      let cur = start;
      const visited = new Set();

      while (cur >= 0 && cur < states.length && !visited.has(cur)) {
        visited.add(cur);
        if (!adFlags[cur]) return cur;
        const next =
          getTransitionTarget(states[cur], "advance") ??
          getTransitionTarget(states[cur], "skip_next");
        if (next === null || next >= states.length) return null;
        cur = next;
      }
      return null;
    }

    function patchStateMachineObject(sm) {
      if (!sm || typeof sm !== "object" || Array.isArray(sm)) {
        return { rewired: 0, remap: null };
      }
      const tracks = Array.isArray(sm.tracks) ? sm.tracks : [];
      const states = Array.isArray(sm.states) ? sm.states : [];
      if (states.length === 0) {
        return { rewired: 0, remap: null };
      }

      const adTrackIndices = new Set();
      for (let i = 0; i < tracks.length; i++) {
        if (isSpotifyAdTrack(tracks[i])) adTrackIndices.add(i);
      }

      const adFlags = states.map((st) => isSpotifyAdState(st, adTrackIndices));
      if (!adFlags.some(Boolean)) {
        return { rewired: 0, remap: null };
      }

      const edgeRemap = states.map((_, i) =>
        adFlags[i] ? followAdEdgesToClean(states, adFlags, i) : i,
      );
      let rewired = 0;

      for (let idx = 0; idx < states.length; idx++) {
        if (adFlags[idx]) continue;
        const st = states[idx];
        const tr = st && st.transitions;
        if (!tr || typeof tr !== "object") continue;

        let cleanSkipNextObj = null;
        if (
          tr.skip_next &&
          typeof tr.skip_next === "object" &&
          typeof tr.skip_next.state_index === "number"
        ) {
          const stIdx = tr.skip_next.state_index;
          if (
            stIdx >= 0 &&
            stIdx < adFlags.length &&
            !adFlags[stIdx] &&
            stIdx !== idx
          ) {
            cleanSkipNextObj = Object.assign({}, tr.skip_next);
          }
        }

        if (
          tr.advance &&
          typeof tr.advance === "object" &&
          typeof tr.advance.state_index === "number"
        ) {
          const advTarget = tr.advance.state_index;
          if (
            advTarget >= 0 &&
            advTarget < adFlags.length &&
            adFlags[advTarget]
          ) {
            if (cleanSkipNextObj) {
              tr.advance = Object.assign({}, cleanSkipNextObj);
              rewired++;
            } else if (
              edgeRemap[advTarget] !== null &&
              edgeRemap[advTarget] !== idx
            ) {
              tr.advance.state_index = edgeRemap[advTarget];
              rewired++;
            }
          }
        }

        for (const edgeKey of ["skip_next", "peek_next"]) {
          const edge = tr[edgeKey];
          if (
            edge &&
            typeof edge === "object" &&
            typeof edge.state_index === "number"
          ) {
            const target = edge.state_index;
            if (
              target >= 0 &&
              target < adFlags.length &&
              adFlags[target] &&
              edgeRemap[target] !== null &&
              edgeRemap[target] !== idx
            ) {
              edge.state_index = edgeRemap[target];
              rewired++;
            }
          }
        }
      }

      if (typeof sm.initial_state_index === "number") {
        const initIdx = sm.initial_state_index;
        if (
          initIdx >= 0 &&
          initIdx < adFlags.length &&
          adFlags[initIdx] &&
          edgeRemap[initIdx] !== null &&
          edgeRemap[initIdx] !== initIdx
        ) {
          sm.initial_state_index = edgeRemap[initIdx];
          rewired++;
        }
      }

      return { rewired, remap: edgeRemap };
    }

    function maybePatchJsonString(rawStr, depth) {
      if (
        typeof rawStr !== "string" ||
        rawStr.length < 16 ||
        rawStr.length > MAX_WS_JSON_LEN
      ) {
        return null;
      }
      const trimmed = rawStr.trimStart();
      if (trimmed.charCodeAt(0) !== 123) return null;
      if (!trimmed.includes("state_machine") && !trimmed.includes("states"))
        return null;

      let parsed;
      try {
        parsed = JSON.parse(rawStr);
      } catch (e) {
        return null;
      }
      const count = patchSpotifyValueRecursive(parsed, depth + 1);
      if (count <= 0) return null;
      try {
        return { text: JSON.stringify(parsed), count };
      } catch (e) {
        return null;
      }
    }

    function patchSpotifyValueRecursive(val, depth) {
      if (!val || typeof val !== "object" || depth > MAX_WS_DEPTH) return 0;
      let total = 0;

      if (Array.isArray(val)) {
        for (let i = 0; i < val.length; i++) {
          const item = val[i];
          if (typeof item === "string") {
            const res = maybePatchJsonString(item, depth);
            if (res) {
              val[i] = res.text;
              total += res.count;
            }
          } else if (item && typeof item === "object") {
            total += patchSpotifyValueRecursive(item, depth + 1);
          }
        }
        return total;
      }

      const hasSm =
        Object.prototype.hasOwnProperty.call(val, "state_machine") &&
        val.state_machine &&
        typeof val.state_machine === "object";

      if (hasSm) {
        const { rewired, remap } = patchStateMachineObject(val.state_machine);
        total += rewired;
        if (
          remap &&
          val.state_ref &&
          typeof val.state_ref === "object" &&
          typeof val.state_ref.state_index === "number"
        ) {
          const ci = val.state_ref.state_index;
          if (
            ci >= 0 &&
            ci < remap.length &&
            remap[ci] !== null &&
            remap[ci] !== ci
          ) {
            val.state_ref.state_index = remap[ci];
            total++;
          }
        }
      } else if (Array.isArray(val.states) && Array.isArray(val.tracks)) {
        return patchStateMachineObject(val).rewired;
      }

      for (const key of Object.keys(val)) {
        if (key === "state_machine") continue;
        const child = val[key];
        if (typeof child === "string") {
          const res = maybePatchJsonString(child, depth);
          if (res) {
            val[key] = res.text;
            total += res.count;
          }
        } else if (child && typeof child === "object") {
          total += patchSpotifyValueRecursive(child, depth + 1);
        }
      }
      return total;
    }

    function resolveDeliveredEvent(evt) {
      if (!evt || typeof evt.data !== "string") return evt;
      if (patchedEventCache.has(evt)) return patchedEventCache.get(evt);

      const res = maybePatchJsonString(evt.data, 0);
      let delivered = evt;
      if (res && res.count > 0) {
        wsPatchedCount += res.count;
        adSkipCount += res.count;
        postBridge({ type: "shield_spotify_ws", count: res.count });
        try {
          delivered = new Proxy(evt, {
            get(target, prop) {
              if (prop === "data") return res.text;
              const v = Reflect.get(target, prop, target);
              return typeof v === "function" ? v.bind(target) : v;
            },
          });
        } catch (e) {
          delivered = evt;
        }
      }
      patchedEventCache.set(evt, delivered);
      return delivered;
    }

    function attachDealerInterceptor(ws) {
      const buckets = { bubble: new Map(), capture: new Map() };
      let origOnMessage = null;

      Object.defineProperty(ws, "addEventListener", {
        configurable: true,
        writable: true,
        value: function (type, listener, options) {
          const isValidListener =
            typeof listener === "function" ||
            (listener && typeof listener.handleEvent === "function");
          if (type !== "message" || !isValidListener) {
            return origAddListener.call(this, type, listener, options);
          }
          const isObj = options && typeof options === "object";
          const capture = isObj ? Boolean(options.capture) : Boolean(options);
          const once = isObj ? Boolean(options.once) : false;
          const bucket = capture ? buckets.capture : buckets.bubble;
          if (bucket.has(listener)) return;

          const wrapped = function (evt) {
            if (once) bucket.delete(listener);
            const delivered = resolveDeliveredEvent(evt);
            if (typeof listener === "function") {
              return listener.call(this, delivered);
            }
            return listener.handleEvent(delivered);
          };
          bucket.set(listener, wrapped);
          return origAddListener.call(this, type, wrapped, options);
        },
      });

      Object.defineProperty(ws, "removeEventListener", {
        configurable: true,
        writable: true,
        value: function (type, listener, options) {
          if (type !== "message" || !listener) {
            return origRemoveListener.call(this, type, listener, options);
          }
          const capture =
            options && typeof options === "object"
              ? Boolean(options.capture)
              : Boolean(options);
          const bucket = capture ? buckets.capture : buckets.bubble;
          const wrapped = bucket.get(listener);
          if (wrapped) {
            bucket.delete(listener);
            return origRemoveListener.call(this, type, wrapped, options);
          }
          return origRemoveListener.call(this, type, listener, options);
        },
      });

      if (origOnMessageDesc && origOnMessageDesc.get && origOnMessageDesc.set) {
        Object.defineProperty(ws, "onmessage", {
          configurable: true,
          enumerable: Boolean(origOnMessageDesc.enumerable),
          get() {
            return origOnMessage;
          },
          set(fn) {
            if (typeof fn === "function") {
              origOnMessage = fn;
              const wrapped = function (evt) {
                return fn.call(this, resolveDeliveredEvent(evt));
              };
              origOnMessageDesc.set.call(this, wrapped);
            } else {
              origOnMessage = null;
              origOnMessageDesc.set.call(this, null);
            }
          },
        });
      }
    }

    try {
      const PatchedWS = new Proxy(OrigWS, {
        construct(target, args, newTarget) {
          const ws = Reflect.construct(
            target,
            args,
            newTarget === PatchedWS ? target : newTarget,
          );
          if (args.length > 0 && isSpotifyDealerUrl(args[0])) {
            try {
              attachDealerInterceptor(ws);
            } catch (e) {}
          }
          return ws;
        },
      });
      Object.defineProperty(window, "WebSocket", {
        value: PatchedWS,
        writable: true,
        enumerable: false,
        configurable: true,
      });
    } catch (e) {}
  }

  // На YouTube синхронизируем только реальные страницы просмотра (игнорируем главную, поиск, каналы)
  function isSyncablePage() {
    if (IS_YT && !IS_YTMUSIC) {
      const p = (location.pathname || "").toLowerCase();
      return (
        p === "/watch" ||
        p.startsWith("/watch/") ||
        p.startsWith("/live/") ||
        p.startsWith("/shorts/") ||
        p.startsWith("/embed/")
      );
    }
    return true;
  }

  function markNavTransition() {
    const now = Date.now();
    navAutoplaySuppressUntil = now + 5000;
    navPauseSuppressUntil = now + 1800;
    expectEcho = null;
    lastSeekReport = 0;
    lastGrabbedHref = "";
  }

  function checkHrefTransition() {
    const cur = String(location.href || "").split("#")[0];
    if (cur && cur !== lastHrefNoHash) {
      lastHrefNoHash = cur;
      markNavTransition();
    }
  }

  // -------------------------------------------------------------------------
  // 1. Перехват ShadowDOM (без патчинга JSON.parse / HTMLMediaElement.play)
  // -------------------------------------------------------------------------
  try {
    const origAttachShadow = Element.prototype.attachShadow;
    Element.prototype.attachShadow = function (init) {
      const sr = origAttachShadow.call(this, init);
      shadowRoots.add(sr);
      return sr;
    };
  } catch (e) {}

  function setExpect(action, time, fromTime = null) {
    expectEcho = {
      action: action,
      time: time,
      fromTime: fromTime,
      until: Date.now() + 4500,
    };
  }

  function setExpectRate(rate) {
    expectRateEcho = { rate: rate, until: Date.now() + 2500 };
  }

  function isRateEcho(rate) {
    if (!expectRateEcho) return false;
    if (Date.now() > expectRateEcho.until) {
      expectRateEcho = null;
      return false;
    }
    return Math.abs(rate - expectRateEcho.rate) < 0.02;
  }

  function isEcho(action, v) {
    if (!expectEcho) return false;
    if (Date.now() > expectEcho.until) {
      expectEcho = null;
      return false;
    }
    const cur = getVideoTime(v);
    const nearTarget =
      expectEcho.time < 0 || Math.abs(cur - expectEcho.time) < 3.5;
    const stillAtOrigin =
      expectEcho.fromTime !== null && Math.abs(cur - expectEcho.fromTime) < 2.5;
    if (!nearTarget && !stillAtOrigin) return false;
    return (
      action === "SEEK" ||
      action === expectEcho.action ||
      expectEcho.action === "SEEK"
    );
  }

  // -------------------------------------------------------------------------
  // 2. Адаптеры нативных плееров (YouTube #movie_player и Netflix appContext)
  // -------------------------------------------------------------------------
  function getYtPlayer() {
    if (!IS_YT || IS_YTMUSIC || !isSyncablePage()) return null;
    try {
      const p = document.getElementById("movie_player");
      if (!p || p.offsetParent === null) return null;
      if (
        typeof p.seekTo !== "function" ||
        typeof p.getCurrentTime !== "function"
      )
        return null;
      return p;
    } catch (e) {
      return null;
    }
  }

  function getNetflixPlayer() {
    if (!IS_NETFLIX) return null;
    try {
      const appCtx = window.netflix && window.netflix.appContext;
      const playerApp = appCtx && appCtx.state && appCtx.state.playerApp;
      const api = playerApp && playerApp.getAPI && playerApp.getAPI();
      const vp = api && api.videoPlayer;
      if (!vp || typeof vp.getAllPlayerSessionIds !== "function") return null;
      const ids = vp.getAllPlayerSessionIds();
      if (!ids || !ids.length) return null;
      const sessionId =
        ids.find((id) => String(id).startsWith("watch-")) || ids[0];
      return vp.getVideoPlayerBySessionId(sessionId) || null;
    } catch (e) {
      return null;
    }
  }

  function getVideoTime(v) {
    if (IS_NETFLIX) {
      const nf = getNetflixPlayer();
      if (nf && typeof nf.getCurrentTime === "function") {
        const ms = Number(nf.getCurrentTime());
        if (isFinite(ms) && ms >= 0) return ms / 1000.0;
      }
    }
    if (IS_YT) {
      const yt = getYtPlayer();
      if (yt) {
        try {
          const sec = Number(yt.getCurrentTime());
          if (isFinite(sec) && sec >= 0) return sec;
        } catch (e) {}
      }
    }
    return v ? Number(v.currentTime) || 0 : 0;
  }

  // -------------------------------------------------------------------------
  // 3. Косметическая чистка рекламных оверлеев (Киносайты + YouTube)
  // -------------------------------------------------------------------------
  function cleanAdOverlays() {
    if (!adCleanupEnabled) return;
    try {
      const badSelectors = [
        '[class*="movie-ads"]',
        '[id*="movie-ads"]',
        '[class*="ad-overlay"]',
        ".b-bnr",
        '[id*="yandex_rtb"]',
        '[class*="adfox"]',
        '[class*="adbetnet"]',
        '[class*="preroll-overlay"]',
        '[id*="preroll"]',
      ];
      if (IS_YT) {
        badSelectors.push(
          "ytd-ad-slot-renderer",
          "ytd-banner-promo-renderer",
          "ytd-in-feed-ad-layout-renderer",
          "ytd-promoted-sparkles-web-renderer",
          "#player-ads",
          ".ytp-ad-overlay-container",
        );
      }
      badSelectors.forEach((sel) => {
        document.querySelectorAll(sel).forEach((el) => {
          if (!el.querySelector("video, iframe, canvas")) {
            el.style.setProperty("display", "none", "important");
          }
        });
      });
    } catch (e) {}
  }
  setInterval(cleanAdOverlays, 1500);

  // -------------------------------------------------------------------------
  // 4. Поиск видео/аудио во всех доступных документах, iframe и ShadowDOM
  // -------------------------------------------------------------------------
  function collectDocuments(doc, docs = [], visited = new Set()) {
    if (!doc || visited.has(doc)) return docs;
    visited.add(doc);
    docs.push(doc);
    try {
      doc.querySelectorAll("iframe").forEach((ifr) => {
        try {
          if (ifr.contentDocument)
            collectDocuments(ifr.contentDocument, docs, visited);
        } catch (err) {}
      });
    } catch (e) {}
    return docs;
  }

  function findAllMedia(root, selector, deep = true, list = []) {
    if (!root) return list;
    try {
      if (root.querySelectorAll) {
        root.querySelectorAll(selector).forEach((el) => list.push(el));
        if (deep && root === document) {
          shadowRoots.forEach((sr) => {
            if (!sr.host || !sr.host.isConnected) {
              shadowRoots.delete(sr);
              return;
            }
            try {
              sr.querySelectorAll(selector).forEach((el) => list.push(el));
            } catch (e) {}
          });
        }
      }
    } catch (e) {}
    return list;
  }

  function getAllAccessibleVideos(deep = true) {
    const docs = collectDocuments(document);
    const list = [];
    docs.forEach((d) => findAllMedia(d, "video", deep, list));
    return list;
  }

  function getAllAccessibleMedia(deep = true) {
    const docs = collectDocuments(document);
    const list = [];
    docs.forEach((d) => findAllMedia(d, "video, audio", deep, list));
    return list;
  }

  // -------------------------------------------------------------------------
  // 5. Детектор и автоскип рекламы (безопасный режим для YouTube + 16x для VAST)
  // -------------------------------------------------------------------------
  function isYtAdPlaying(v) {
    if (!IS_YT || (v && v.__opvs_notAd)) return false;
    try {
      const doc = (v && v.ownerDocument) || document;
      const player =
        (v && v.closest && v.closest(".html5-video-player")) ||
        doc.querySelector(".html5-video-player");
      if (!player) return false;
      return (
        player.classList.contains("ad-showing") ||
        player.classList.contains("ad-interrupting")
      );
    } catch (e) {
      return false;
    }
  }

  function hasAdSignature(v) {
    try {
      const src = (
        (v.currentSrc || v.src || "") +
        " " +
        (v.className || "") +
        " " +
        (v.id || "")
      ).toLowerCase();
      if (
        src.includes("vast") ||
        src.includes("preroll") ||
        src.includes("midroll") ||
        src.includes("adfox") ||
        src.includes("adv_video")
      ) {
        return true;
      }
      const p = v.parentElement;
      if (p) {
        const pCls = ((p.className || "") + " " + (p.id || "")).toLowerCase();
        if (
          pCls.includes("vast") ||
          pCls.includes("preroll") ||
          pCls.includes("ad-container")
        ) {
          return true;
        }
      }
    } catch (e) {}
    return false;
  }

  function isAdPreroll(v) {
    if (!adCleanupEnabled || !v || v.__opvs_notAd) return false;
    if (IS_YT) return isYtAdPlaying(v);
    if (IS_NETFLIX || IS_TWITCH || IS_WEBAPP) return false;
    return hasAdSignature(v);
  }

  function restoreFromAd(v) {
    if (v && v.__opvs_wasAd) {
      v.__opvs_wasAd = false;
      try {
        v.playbackRate =
          typeof v.__opvs_prevRate === "number" && v.__opvs_prevRate > 0
            ? v.__opvs_prevRate
            : 1.0;
      } catch (e) {}
      if (v.__opvs_prevMuted !== undefined) {
        try {
          v.muted = v.__opvs_prevMuted;
        } catch (e) {}
      }
    }
  }

  function markVisibleVideosNotAd() {
    getAllAccessibleVideos(true).forEach((v) => {
      v.__opvs_notAd = true;
      restoreFromAd(v);
    });
  }

  function clickSkipButtons(doc) {
    try {
      const skipSelectors = [
        ".ytp-skip-ad-button",
        ".ytp-ad-skip-button",
        ".ytp-ad-skip-button-modern",
        ".ytp-ad-skip-button-slot button",
        ".ytp-ad-overlay-close-button",
        '[class*="skip-ad"]',
        '[class*="ad-skip"]',
        '[class*="skip_ad"]',
        "[data-skip]",
        ".vjs-skip-ad",
        ".pjs-skip",
      ];
      for (const sel of skipSelectors) {
        doc.querySelectorAll(sel).forEach((btn) => {
          if (btn.offsetParent !== null) {
            try {
              btn.click();
            } catch (e) {}
          }
        });
      }
      if (!IS_YT) {
        doc.querySelectorAll("button, div, span, a").forEach((el) => {
          if (el.childElementCount > 2) return;
          const txt = (el.textContent || "").trim().toLowerCase();
          if (
            txt === "пропустить" ||
            txt === "пропустить рекламу" ||
            txt === "закрыть рекламу" ||
            txt === "skip ad" ||
            txt === "skip ads" ||
            txt === "skip"
          ) {
            if (el.offsetParent !== null) {
              try {
                el.click();
              } catch (e) {}
            }
          }
        });
      }
    } catch (e) {}
  }

  function handlePrerollAcceleration(v) {
    if (!isAdPreroll(v)) {
      restoreFromAd(v);
      return false;
    }

    if (!v.__opvs_wasAd) {
      v.__opvs_wasAd = true;
      v.__opvs_prevMuted = v.muted;
      v.__opvs_prevRate = v.playbackRate || 1.0;
      adSkipCount++;
    }

    try {
      v.muted = true;
    } catch (e) {}
    if (IS_YT) {
      // На YouTube не трогаем currentTime и не ставим >2x — иначе плеер падает в errorScreen
      if (v.playbackRate < 2.0) {
        try {
          v.playbackRate = 2.0;
        } catch (e) {}
      }
    } else if (v.playbackRate < 8) {
      try {
        v.playbackRate = 16.0;
      } catch (e) {
        try {
          v.playbackRate = 4.0;
        } catch (err) {}
      }
    }

    clickSkipButtons(v.ownerDocument || document);
    return true;
  }

  // -------------------------------------------------------------------------
  // 6. Audio Ducking по всем медиа-элементам (сохраняя пользовательский volume)
  // -------------------------------------------------------------------------
  function applyDuckToElement(el, mult) {
    if (!el || typeof el.volume !== "number") return;
    const clamped = Math.max(0.05, Math.min(1.0, Number(mult) || 1.0));
    try {
      if (clamped < 0.995) {
        if (typeof el.__opvs_baseVol !== "number") {
          el.__opvs_baseVol = el.volume;
        }
        const target = Math.max(
          0.0,
          Math.min(1.0, el.__opvs_baseVol * clamped),
        );
        if (Math.abs(el.volume - target) > 0.004) {
          el.__opvs_settingVol = true;
          el.volume = target;
          el.__opvs_settingVol = false;
        }
      } else if (typeof el.__opvs_baseVol === "number") {
        const restore = Math.max(0.0, Math.min(1.0, el.__opvs_baseVol));
        el.__opvs_baseVol = undefined;
        if (Math.abs(el.volume - restore) > 0.004) {
          el.__opvs_settingVol = true;
          el.volume = restore;
          el.__opvs_settingVol = false;
        }
      }
    } catch (e) {
      el.__opvs_settingVol = false;
    }
  }

  function hookMediaForDucking(el) {
    if (!el || el.__opvs_duckHooked) return;
    el.__opvs_duckHooked = true;
    el.addEventListener("volumechange", () => {
      if (el.__opvs_settingVol) return;
      if (currentDuckMult < 0.995) {
        el.__opvs_baseVol = Math.max(
          0.0,
          Math.min(1.0, el.volume / Math.max(0.05, currentDuckMult)),
        );
      } else {
        el.__opvs_baseVol = undefined;
      }
    });
    if (currentDuckMult < 0.995) {
      applyDuckToElement(el, currentDuckMult);
    }
  }

  function applyDuckingLocally(mult) {
    const clamped = Math.max(0.05, Math.min(1.0, Number(mult) || 1.0));
    currentDuckMult = clamped;
    const media = getAllAccessibleMedia(true);
    media.forEach((el) => {
      hookMediaForDucking(el);
      applyDuckToElement(el, clamped);
    });
  }

  // -------------------------------------------------------------------------
  // 7. Выбор основного видео и хук событий синхронизации
  // -------------------------------------------------------------------------
  function isYtSecondaryVideo(v) {
    if (!IS_YT || IS_YTMUSIC) return false;
    try {
      return Boolean(
        v.closest(
          "#inline-preview-player, ytd-video-preview, ytd-miniplayer, ytd-channel-video-player-renderer",
        ),
      );
    } catch (e) {
      return false;
    }
  }

  function selectPrimaryVideo(videos) {
    if (!isSyncablePage()) return null;
    const candidates = videos.filter((v) => {
      if (isAdPreroll(v) || isYtSecondaryVideo(v)) return false;
      try {
        const r = v.getBoundingClientRect();
        if (r.width > 0 && r.height > 0 && (r.width < 120 || r.height < 70))
          return false;
      } catch (e) {}
      return true;
    });
    if (candidates.length === 0) return null;
    if (IS_YT && !IS_YTMUSIC) {
      const mainYt = candidates.find((v) => {
        try {
          return Boolean(v.closest("#movie_player"));
        } catch (e) {
          return false;
        }
      });
      if (mainYt) return mainYt;
    }
    if (candidates.length === 1) return candidates[0];
    return candidates.sort((a, b) => {
      const ra = a.getBoundingClientRect();
      const rb = b.getBoundingClientRect();
      const areaA = ra.width * ra.height;
      const areaB = rb.width * rb.height;
      const playingBonusA = !a.paused && a.readyState >= 2 ? 250000 : 0;
      const playingBonusB = !b.paused && b.readyState >= 2 ? 250000 : 0;
      const durA =
        isFinite(a.duration) && a.duration > 0
          ? Math.min(a.duration, 14400) * 10
          : 0;
      const durB =
        isFinite(b.duration) && b.duration > 0
          ? Math.min(b.duration, 14400) * 10
          : 0;
      return areaB + playingBonusB + durB - (areaA + playingBonusA + durA);
    })[0];
  }

  function notifyVideoGrabbedIfNeeded(videos) {
    if (!isSyncablePage()) return;
    const curHref = String(location.href || "").split("#")[0];
    if (!curHref || curHref === lastGrabbedHref) return;
    const primary = selectPrimaryVideo(videos);
    if (!primary) return;
    lastGrabbedHref = curHref;
    try {
      window.top.postMessage(
        {
          __opvs_tok: TOKEN,
          __opvs_grabber_ping: true,
          count: Math.max(1, hookedVideoCount),
        },
        "*",
      );
    } catch (e) {}
  }

  function applyPendingSeekIfReady(v) {
    if (!v || !v.__opvs_pendingCmd) return;
    if (isAdPreroll(v)) {
      handlePrerollAcceleration(v);
      return;
    }
    const pending = v.__opvs_pendingCmd;
    v.__opvs_pendingCmd = null;
    let target = pending.time;
    if (pending.action === "PLAY" && target >= 0) {
      const elapsed = Math.max(0, (Date.now() - pending.at) / 1000.0);
      const rate =
        isFinite(v.playbackRate) && v.playbackRate > 0.1 ? v.playbackRate : 1.0;
      target = Math.max(0, target + elapsed * rate);
    }
    applyCommandLocally(pending.action, target);
  }

  function reportProgress(v, force) {
    if (IS_WEBAPP || !isSyncablePage()) return;
    if (!v || isAdPreroll(v)) return;
    const primary = selectPrimaryVideo(getAllAccessibleVideos(true));
    if (!primary || primary !== v) return;
    const dur = Number(v.duration);
    if (!isFinite(dur) || dur < 30 || dur > 86400) return;
    const now = Date.now();
    if (!force && now - lastProgressReport < 2500) return;
    lastProgressReport = now;
    const curTime = getVideoTime(v);
    try {
      window.top.postMessage(
        {
          __opvs_tok: TOKEN,
          __opvs_progress: true,
          pos: curTime,
          dur: dur,
          paused: Boolean(v.paused),
          player_host: HOST,
        },
        "*",
      );
    } catch (e) {}
  }

  function hookSingleVideo(v) {
    hookMediaForDucking(v);
    if (v.__opvs_vHooked) return;
    v.__opvs_vHooked = true;
    v.__opvs_lastTime = getVideoTime(v);
    hookedVideoCount++;

    const report = (action) => {
      checkHrefTransition();
      if (!isSyncablePage()) return;
      if (handlePrerollAcceleration(v)) return;
      const primary = selectPrimaryVideo(getAllAccessibleVideos(true));
      if (!primary || primary !== v) return;
      const curTime = getVideoTime(v);
      const now = Date.now();
      if (
        (action === "PLAY" || action === "SEEK") &&
        now < navAutoplaySuppressUntil &&
        curTime < 3.0
      ) {
        v.__opvs_lastTime = curTime;
        return;
      }
      if (action === "PAUSE" && now < navPauseSuppressUntil) {
        v.__opvs_lastTime = curTime;
        return;
      }
      if (isEcho(action, v)) {
        v.__opvs_lastTime = curTime;
        return;
      }

      if (action === "SEEK" && now - lastSeekReport < 220) return;
      lastSeekReport = now;
      v.__opvs_lastTime = curTime;

      try {
        window.top.postMessage(
          {
            __opvs_tok: TOKEN,
            __opvs_evt: true,
            action: action,
            time: curTime,
          },
          "*",
        );
      } catch (e) {}
    };

    const onReady = () => {
      if (isAdPreroll(v)) {
        handlePrerollAcceleration(v);
        return;
      }
      restoreFromAd(v);
      applyPendingSeekIfReady(v);
      notifyVideoGrabbedIfNeeded(getAllAccessibleVideos(false));
      reportProgress(v, true);
    };

    v.addEventListener("loadedmetadata", onReady);
    v.addEventListener("canplay", onReady);
    v.addEventListener("durationchange", onReady);
    v.addEventListener("play", () => {
      report("PLAY");
      reportProgress(v, true);
    });
    v.addEventListener("pause", () => {
      if (!v.seeking) report("PAUSE");
    });
    v.addEventListener("seeked", () => report("SEEK"));

    v.__opvs_lastRate = v.playbackRate || 1;
    v.addEventListener("ratechange", () => {
      checkHrefTransition();
      if (!isSyncablePage()) return;
      if (v.__opvs_wasAd || isAdPreroll(v)) return;
      const rate = Math.round((Number(v.playbackRate) || 1) * 100) / 100;
      if (!isFinite(rate) || rate < 0.25 || rate > 4) return;
      const primary = selectPrimaryVideo(getAllAccessibleVideos(true));
      if (!primary || primary !== v) return;
      if (isRateEcho(rate)) {
        v.__opvs_lastRate = rate;
        return;
      }
      if (Math.abs(rate - (v.__opvs_lastRate || 1)) < 0.01) return;
      v.__opvs_lastRate = rate;
      try {
        window.top.postMessage(
          {
            __opvs_tok: TOKEN,
            __opvs_evt: true,
            action: "RATE",
            time: rate,
          },
          "*",
        );
      } catch (e) {}
    });

    v.addEventListener("timeupdate", () => {
      if (!isSyncablePage()) return;
      if (handlePrerollAcceleration(v)) return;
      const curTime = getVideoTime(v);
      if (v.seeking || isEcho("SEEK", v)) {
        v.__opvs_lastTime = curTime;
        return;
      }
      if (Math.abs(curTime - v.__opvs_lastTime) > 1.8) {
        report("SEEK");
      }
      v.__opvs_lastTime = curTime;
      if (!v.paused) {
        reportProgress(v, false);
      }
    });
  }

  function hookVideos() {
    checkHrefTransition();
    scanTick++;
    const deep = scanTick % 3 === 0;
    const videos = getAllAccessibleVideos(deep);
    videos.forEach((v) => {
      hookSingleVideo(v);
      if (isAdPreroll(v)) {
        handlePrerollAcceleration(v);
      } else if (v.__opvs_wasAd) {
        restoreFromAd(v);
        applyPendingSeekIfReady(v);
      }
    });
    notifyVideoGrabbedIfNeeded(videos);
    if (currentDuckMult < 0.995) {
      getAllAccessibleMedia(deep).forEach((el) => {
        hookMediaForDucking(el);
        applyDuckToElement(el, currentDuckMult);
      });
    }
  }

  let hookTimer = null;
  function scheduleHook() {
    if (hookTimer) return;
    hookTimer = setTimeout(() => {
      hookTimer = null;
      hookVideos();
    }, 500);
  }
  try {
    new MutationObserver(scheduleHook).observe(
      document.documentElement || document,
      {
        childList: true,
        subtree: true,
      },
    );
  } catch (e) {}
  setInterval(hookVideos, 1200);

  // -------------------------------------------------------------------------
  // 8. Каскадные команды по фреймам (PLAY / PAUSE / SEEK / RATE / DUCK)
  // -------------------------------------------------------------------------
  function cascadeCommandToChildren(msg) {
    try {
      const len = window.frames.length;
      for (let i = 0; i < len; i++) {
        try {
          window.frames[i].postMessage(msg, "*");
        } catch (e) {}
      }
    } catch (e) {}
  }

  function applyCommandLocally(action, time) {
    if (!isSyncablePage()) return;
    const videos = getAllAccessibleVideos(true);
    const primary = selectPrimaryVideo(videos);
    const nf = getNetflixPlayer();
    const yt = getYtPlayer();

    if (action === "RATE") {
      if (!isFinite(time) || time < 0.25 || time > 4) return;
      setExpectRate(time);
      if (yt && typeof yt.setPlaybackRate === "function") {
        try {
          yt.setPlaybackRate(time);
        } catch (e) {}
        if (primary) primary.__opvs_lastRate = time;
        return;
      }
      videos.forEach((v) => {
        if (isAdPreroll(v) || v.__opvs_wasAd) {
          v.__opvs_prevRate = time;
          return;
        }
        if (primary && v !== primary) return;
        v.__opvs_lastRate = time;
        try {
          v.preservesPitch = true;
          v.playbackRate = time;
        } catch (e) {}
      });
      return;
    }

    const originTime = primary ? getVideoTime(primary) : null;
    setExpect(action, time, originTime);

    if (nf) {
      if (time >= 0 && typeof nf.seek === "function") {
        const curSec = getVideoTime(primary);
        if (Math.abs(curSec - time) > 0.25 || action === "SEEK") {
          try {
            nf.seek(Math.round(time * 1000));
          } catch (e) {}
          if (primary) primary.__opvs_lastTime = time;
        }
      }
      if (action === "PLAY" && typeof nf.play === "function") {
        try {
          nf.play();
        } catch (e) {}
        return;
      }
      if (action === "PAUSE" && typeof nf.pause === "function") {
        try {
          nf.pause();
        } catch (e) {}
        return;
      }
      if (action === "SEEK") return;
    }

    if (yt && primary && !isAdPreroll(primary) && primary.readyState >= 1) {
      try {
        if (time >= 0) {
          const curSec = getVideoTime(primary);
          if (Math.abs(curSec - time) > 0.25 || action === "SEEK") {
            yt.seekTo(time, true);
            primary.__opvs_lastTime = time;
          }
        }
        if (action === "PLAY" && typeof yt.playVideo === "function") {
          yt.playVideo();
        } else if (action === "PAUSE" && typeof yt.pauseVideo === "function") {
          yt.pauseVideo();
        }
        return;
      } catch (e) {}
    }

    videos.forEach((v) => {
      if (isAdPreroll(v)) {
        handlePrerollAcceleration(v);
        if (time >= 0) {
          v.__opvs_pendingCmd = { action: action, time: time, at: Date.now() };
        }
        return;
      }
      if (primary && v !== primary) return;
      if (v.readyState < 1) {
        if (time >= 0) {
          v.__opvs_pendingCmd = { action: action, time: time, at: Date.now() };
        }
        return;
      }
      if (time >= 0) {
        if (Math.abs(v.currentTime - time) > 0.25 || action === "SEEK") {
          try {
            v.currentTime = time;
            v.__opvs_lastTime = time;
          } catch (e) {}
        }
      }
      if (action === "PLAY" && v.paused) v.play().catch(() => {});
      if (action === "PAUSE" && !v.paused) v.pause();
    });
  }

  function queryLocalState() {
    if (!isSyncablePage()) return false;
    const videos = getAllAccessibleVideos(true);
    const primary = selectPrimaryVideo(videos);
    const nf = getNetflixPlayer();
    const yt = getYtPlayer();
    if (
      primary &&
      (primary.readyState >= 1 || getVideoTime(primary) > 0 || nf || yt)
    ) {
      try {
        const curRate =
          Math.round((Number(primary.playbackRate) || 1) * 100) / 100;
        if (isFinite(curRate) && curRate >= 0.25 && curRate <= 4) {
          window.top.postMessage(
            {
              __opvs_tok: TOKEN,
              __opvs_evt: true,
              action: "RATE",
              time: curRate,
            },
            "*",
          );
        }
        let paused = Boolean(primary.paused);
        if (nf && typeof nf.isPaused === "function") {
          paused = Boolean(nf.isPaused());
        } else if (yt && typeof yt.getPlayerState === "function") {
          const st = yt.getPlayerState();
          // 1 = playing, 3 = buffering
          paused = st !== 1 && st !== 3;
        }
        window.top.postMessage(
          {
            __opvs_tok: TOKEN,
            __opvs_evt: true,
            action: paused ? "PAUSE" : "PLAY",
            time: getVideoTime(primary),
          },
          "*",
        );
        return true;
      } catch (err) {}
    }
    return false;
  }

  window.addEventListener("message", (e) => {
    if (!e.data || typeof e.data !== "object" || e.data.__opvs_tok !== TOKEN)
      return;

    if (e.data.__opvs_ad_cleanup !== undefined) {
      if (e.source !== window && e.source !== window.parent) return;
      adCleanupEnabled = Boolean(e.data.__opvs_ad_cleanup);
      if (!adCleanupEnabled) {
        getAllAccessibleVideos(true).forEach((v) => restoreFromAd(v));
      }
      cascadeCommandToChildren(e.data);
      return;
    }

    if (e.data.__opvs_not_ad) {
      if (e.source !== window && e.source !== window.parent) return;
      markVisibleVideosNotAd();
      cascadeCommandToChildren(e.data);
      return;
    }

    if (e.data.__opvs_duck) {
      if (e.source !== window && e.source !== window.parent) return;
      applyDuckingLocally(Number(e.data.mult));
      cascadeCommandToChildren(e.data);
      return;
    }

    if (e.data.__opvs_query_state) {
      if (e.source !== window && e.source !== window.parent) return;
      queryLocalState();
      cascadeCommandToChildren(e.data);
      return;
    }

    if (e.data.__opvs_cmd) {
      if (e.source !== window && e.source !== window.parent) return;
      const action = e.data.action;
      const time = Number(e.data.time);
      if (
        !["PLAY", "PAUSE", "SEEK", "RATE"].includes(action) ||
        !isFinite(time)
      )
        return;
      applyCommandLocally(action, time);
      cascadeCommandToChildren(e.data);
      return;
    }

    if (window === window.top) {
      if (e.data.__opvs_reload_page) {
        location.reload();
        return;
      }
      if (e.data.__opvs_grabber_ping) {
        postBridge({ type: "video_grabbed", count: Number(e.data.count) || 1 });
      }
      if (e.data.__opvs_evt) {
        postBridge({
          type: "video_event",
          action: String(e.data.action || ""),
          time: Number(e.data.time) || 0,
        });
      }
      if (e.data.__opvs_progress) {
        const rawTitle = (document.title || "")
          .trim()
          .replace(/^\(\d+\)\s*/, "")
          .slice(0, 160);
        postBridge({
          type: "video_progress",
          url: String(location.href || ""),
          title: rawTitle,
          pos: Number(e.data.pos) || 0,
          dur: Number(e.data.dur) || 0,
          paused: Boolean(e.data.paused),
          player_host:
            typeof e.data.player_host === "string"
              ? e.data.player_host.slice(0, 120)
              : "",
        });
      }
      if (e.data.__opvs_force_exit_fs) {
        if (document.fullscreenElement)
          document.exitFullscreen().catch(() => {});
        postBridge({ type: "exit_fullscreen" });
      }
      if (e.data.__opvs_maybe_exit_fs) {
        if (document.fullscreenElement || document.webkitFullscreenElement) {
          if (document.fullscreenElement)
            document.exitFullscreen().catch(() => {});
          postBridge({ type: "exit_fullscreen" });
        }
      }
    }
  });

  document.addEventListener(
    "keydown",
    (e) => {
      if (e.key === "F5") {
        e.preventDefault();
        if (window.top === window) {
          location.reload();
        } else {
          try {
            window.top.postMessage(
              { __opvs_tok: TOKEN, __opvs_reload_page: true },
              "*",
            );
          } catch (err) {}
        }
        return;
      }
      if (e.key === "F11") {
        if (document.fullscreenElement) {
          document.exitFullscreen().catch(() => {});
        }
        if (window.top === window) {
          postBridge({ type: "exit_fullscreen" });
        } else {
          try {
            window.top.postMessage(
              { __opvs_tok: TOKEN, __opvs_force_exit_fs: true },
              "*",
            );
          } catch (err) {}
        }
      } else if (e.key === "Escape") {
        const inDomFs = Boolean(
          document.fullscreenElement || document.webkitFullscreenElement,
        );
        if (window.top === window) {
          if (inDomFs) {
            if (document.fullscreenElement) {
              document.exitFullscreen().catch(() => {});
            }
            postBridge({ type: "exit_fullscreen" });
          }
        } else {
          try {
            if (inDomFs) {
              if (document.fullscreenElement) {
                document.exitFullscreen().catch(() => {});
              }
              window.top.postMessage(
                { __opvs_tok: TOKEN, __opvs_force_exit_fs: true },
                "*",
              );
            } else {
              window.top.postMessage(
                { __opvs_tok: TOKEN, __opvs_maybe_exit_fs: true },
                "*",
              );
            }
          } catch (err) {}
        }
      }
    },
    true,
  );

  // -------------------------------------------------------------------------
  // 9. Верхнее окно: SPA-трекер URL/title, API для Rust и Web-Apps метаданные
  // -------------------------------------------------------------------------
  if (window === window.top) {
    let lastUrlSig = "";

    function cleanTitle() {
      const raw = (document.title || "").trim();
      return raw.replace(/^\(\d+\)\s*/, "").slice(0, 120);
    }

    function emitUrlChanged(force = false) {
      try {
        const href = String(location.href || "");
        if (!href.startsWith("http://") && !href.startsWith("https://")) return;
        const title = cleanTitle();
        const sig = href + "|" + title;
        if (!force && sig === lastUrlSig) return;
        lastUrlSig = sig;
        postBridge({ type: "url_changed", url: href, title: title });
      } catch (e) {}
    }

    function onSpaRouteChange() {
      checkHrefTransition();
      emitUrlChanged(false);
      setTimeout(() => {
        checkHrefTransition();
        hookVideos();
        emitUrlChanged(false);
      }, 450);
    }

    window.addEventListener("popstate", onSpaRouteChange);
    window.addEventListener("hashchange", onSpaRouteChange);
    if (IS_YT) {
      window.addEventListener("yt-navigate-start", markNavTransition);
      window.addEventListener("yt-navigate-finish", onSpaRouteChange);
      window.addEventListener("yt-page-data-updated", () => {
        emitUrlChanged(false);
        hookVideos();
      });
    }
    window.addEventListener("DOMContentLoaded", () => emitUrlChanged(true));
    setInterval(() => emitUrlChanged(false), 1200);

    defHidden("__opvs_BroadcastToFrames_" + TOKEN, function (action, time) {
      const msg = {
        __opvs_tok: TOKEN,
        __opvs_cmd: true,
        action: action,
        time: time,
      };
      applyCommandLocally(action, time);
      cascadeCommandToChildren(msg);
    });
    defHidden("__opvs_RequestCurrentVideoState_" + TOKEN, function () {
      const msg = { __opvs_tok: TOKEN, __opvs_query_state: true };
      queryLocalState();
      cascadeCommandToChildren(msg);
    });
    defHidden("__opvs_SetAdCleanup_" + TOKEN, function (enabled) {
      adCleanupEnabled = Boolean(enabled);
      if (!adCleanupEnabled) {
        getAllAccessibleVideos(true).forEach((v) => restoreFromAd(v));
      }
      cascadeCommandToChildren({
        __opvs_tok: TOKEN,
        __opvs_ad_cleanup: adCleanupEnabled,
      });
    });
    defHidden("__opvs_MarkNotAd_" + TOKEN, function () {
      const msg = { __opvs_tok: TOKEN, __opvs_not_ad: true };
      markVisibleVideosNotAd();
      cascadeCommandToChildren(msg);
    });
    defHidden("__opvs_SetDucking_" + TOKEN, function (mult) {
      const safe = Math.max(0.05, Math.min(1.0, Number(mult) || 1.0));
      const msg = { __opvs_tok: TOKEN, __opvs_duck: true, mult: safe };
      applyDuckingLocally(safe);
      cascadeCommandToChildren(msg);
    });
    defHidden("__opvs_WebAppMediaCmd_" + TOKEN, function (cmd) {
      if (!IS_WEBAPP) return;
      const clickSel = (sels) => {
        for (const s of sels) {
          const el = document.querySelector(s);
          if (el) {
            el.click();
            return true;
          }
        }
        return false;
      };
      if (IS_SPOTIFY) {
        if (cmd === "NEXT") {
          clickSel(['[data-testid="control-button-skip-forward"]']);
          return;
        }
        if (cmd === "PREV") {
          clickSel(['[data-testid="control-button-skip-back"]']);
          return;
        }
        const btn = document.querySelector(
          '[data-testid="control-button-playpause"]',
        );
        if (btn) {
          const label = (btn.getAttribute("aria-label") || "").toLowerCase();
          const isPlaying = label.includes("pause") || label.includes("пауза");
          if (
            cmd === "TOGGLE" ||
            (cmd === "PLAY" && !isPlaying) ||
            (cmd === "PAUSE" && isPlaying)
          ) {
            btn.click();
          }
        }
        return;
      }
      if (IS_YTMUSIC) {
        if (cmd === "NEXT") {
          clickSel([".next-button"]);
          return;
        }
        if (cmd === "PREV") {
          clickSel([".previous-button"]);
          return;
        }
        const v = document.querySelector("video");
        if (v) {
          if (cmd === "PLAY" && v.paused) v.play().catch(() => {});
          else if (cmd === "PAUSE" && !v.paused) v.pause();
          else if (cmd === "TOGGLE") {
            if (v.paused) v.play().catch(() => {});
            else v.pause();
          }
        } else {
          clickSel(["#play-pause-button", ".play-pause-button"]);
        }
        return;
      }
      if (IS_SOUNDCLOUD) {
        if (cmd === "NEXT") {
          clickSel([".skipControl__next"]);
          return;
        }
        if (cmd === "PREV") {
          clickSel([".skipControl__previous"]);
          return;
        }
        clickSel([".playControl"]);
      }
    });

    if (IS_WEBAPP) {
      let lastMetaSig = "";
      setInterval(() => {
        try {
          const ms = navigator.mediaSession;
          const meta = ms && ms.metadata ? ms.metadata : null;
          const title = meta && meta.title ? String(meta.title) : "";
          const artist = meta && meta.artist ? String(meta.artist) : "";
          let playing = ms ? ms.playbackState === "playing" : false;
          if (IS_SPOTIFY) {
            const btn = document.querySelector(
              '[data-testid="control-button-playpause"]',
            );
            if (btn) {
              const lbl = (btn.getAttribute("aria-label") || "").toLowerCase();
              playing = lbl.includes("pause") || lbl.includes("пауза");
            }
          }
          const sig = title + "|" + artist + "|" + (playing ? "1" : "0");
          if (title && sig !== lastMetaSig) {
            lastMetaSig = sig;
            postBridge({
              type: "media_meta",
              title: title,
              artist: artist,
              playing: playing,
            });
          }
        } catch (e) {}
      }, 900);
    }

    defHidden("__opvs_GetGrabberDebug_" + TOKEN, function () {
      const docs = collectDocuments(document);
      const vids = getAllAccessibleVideos(true).map((v) => ({
        src: (v.currentSrc || v.src || "").slice(0, 90),
        duration: isFinite(v.duration) ? Math.round(v.duration) : -1,
        time: Math.round(getVideoTime(v) * 10) / 10,
        paused: v.paused,
        readyState: v.readyState,
        isAd: isAdPreroll(v),
      }));
      return JSON.stringify({
        url: location.href,
        syncable: isSyncablePage(),
        ytApi: Boolean(getYtPlayer()),
        netflixApi: Boolean(getNetflixPlayer()),
        duckMult: currentDuckMult,
        docsCount: docs.length,
        framesCount: window.frames.length,
        hookedVideoCount: hookedVideoCount,
        adSkipCount: adSkipCount,
        wsPatchedCount: wsPatchedCount,
        videos: vids,
      });
    });
  }
})();
