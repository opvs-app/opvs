-- Официальный Luau-плагин OPVS: автотрекер аниме и локальный дневник Shikimori.
-- Поддерживает локальные файлы, онлайн-просмотр в WebView2 (Слой 1: кэш списка Shikimori,
-- Слой 2: детект аниме-iframe Kodik/AniBoom и др., Слой 3: ручное добавление в «Смотрю» и ignore-лист),
-- глазики seen/unseen в плейлисте, привязку папки/страницы, зеркала с авто-фейловером и OAuth2 (PKCE / Confidential).

local DEFAULT_API_BASE = "https://shikimori.io"
local DEFAULT_FALLBACK_MIRRORS = "https://shikimori.co, https://shiki.one"
local DEFAULT_OAUTH_APP_NAME = "OPVS"
local OAUTH_REDIRECT_URI = "urn:ietf:wg:oauth:2.0:oob"
local BROWSER_USER_AGENT = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36"

local DEFAULT_WATCH_THRESHOLD = 0.80
local MIN_TRACK_DURATION_SEC = 180 -- отсекаем короткие клипы/трейлеры (< 3 мин)
local SEARCH_CACHE_TTL_SEC = 60
local HTTP_TIMEOUT_MS = 7000
local TOKEN_REFRESH_LEAD_SEC = 300 -- обновляем access_token за 5 мин до истечения
local MAX_DIARY_DISPLAY = 18

local search_cache = {}
local auto_match_tried = {}
local marked_uris = {}
local last_playlist_uris: { string } = {}
local active_mirror_override: string? = nil
local pending_pkce_verifier: string? = nil

local last_web_page: {
	uri: string,
	norm_url: string,
	title: string,
	player_host: string,
	has_video: boolean,
	duration: number,
}? = nil

local current_session: {
	uri: string,
	is_web: boolean,
	raw_title: string,
	parsed_title: string,
	player_host: string,
	folder_key: string?,
	key: string,
	season: number?,
	episode: number?,
	duration: number,
	marked: boolean,
	unmarked: boolean,
}? = nil

-- ── Базовые утилиты ──────────────────────────────────────────────────────────

local function now_clock(): number
	if os and os.clock then
		return os.clock()
	end
	return 0
end

local function now_unix(): number
	if os and os.time then
		return os.time()
	end
	return math.floor(now_clock())
end

local function trim(s: any): string
	if type(s) ~= "string" then
		return ""
	end
	return (string.gsub(s, "^%s*(.-)%s*$", "%1"))
end

-- Важно: JSON null из mlua приходит как lightuserdata, поэтому проверяем type() явно.
local function str_or(val: any, fallback: string): string
	if type(val) == "string" then
		local clean = trim(val)
		if clean ~= "" then
			return clean
		end
	end
	return fallback
end

local function num_or(val: any, fallback: number): number
	local n = tonumber(val)
	if n and n == n then
		return n
	end
	return fallback
end

local function utf8_lower(s: string): string
	local low = string.lower(s)
	local res = string.gsub(low, "\208([\129\144-\175])", function(ch: string)
		local b = string.byte(ch)
		if b == 129 then
			return "\209\145" -- Ё -> ё
		elseif b <= 159 then
			return "\208" .. string.char(b + 32) -- А-П -> а-п
		else
			return "\209" .. string.char(b - 32) -- Р-Я -> р-я
		end
	end)
	return res
end

local function url_encode(s: string): string
	local encoded = string.gsub(s, "([^%w%-_%.~])", function(c: string)
		return string.format("%%%02X", string.byte(c))
	end)
	return encoded
end

local function form_encode(fields: { { string } }): string
	local parts = {}
	for _, pair in ipairs(fields) do
		table.insert(parts, url_encode(pair[1]) .. "=" .. url_encode(pair[2]))
	end
	return table.concat(parts, "&")
end

local function starts_with_ci(s: string, prefix: string): boolean
	return string.sub(utf8_lower(s), 1, #prefix) == utf8_lower(prefix)
end

local function is_web_uri(uri: string): boolean
	local s = trim(uri)
	return starts_with_ci(s, "http://") or starts_with_ci(s, "https://")
end

local function normalize_base_url(raw: any): string?
	local s = trim(raw)
	if s == "" then
		return nil
	end
	s = string.gsub(s, "/+$", "")
	if not (starts_with_ci(s, "https://") or starts_with_ci(s, "http://")) then
		if string.match(s, "^[%w%-%.]+(:%d+)?$") then
			s = "https://" .. s
		else
			return nil
		end
	end
	local low = string.lower(s)
	if low == "https://shikimori.one" or low == "http://shikimori.one" or low == "https://www.shikimori.one" then
		return DEFAULT_API_BASE
	end
	return s
end

-- ── Конфигурация, зеркала, привязки, ignore-лист и кэш списка Shikimori ──────

local function get_primary_api_base(): string
	local raw = opvs.storage.get("api_base")
	local norm = normalize_base_url(raw)
	if norm then
		return norm
	end
	return DEFAULT_API_BASE
end

local function get_api_base(): string
	if active_mirror_override and active_mirror_override ~= "" then
		return active_mirror_override
	end
	return get_primary_api_base()
end

local function is_loopback_base(base: string): boolean
	local low = string.lower(base)
	return starts_with_ci(low, "http://127.0.0.1")
		or starts_with_ci(low, "http://localhost")
		or starts_with_ci(low, "https://127.0.0.1")
		or starts_with_ci(low, "https://localhost")
end

local function get_candidate_bases(): { string }
	local out = {}
	local seen = {}

	local function push_base(raw: any)
		local norm = normalize_base_url(raw)
		if not norm then
			return
		end
		local key = string.lower(norm)
		if not seen[key] then
			seen[key] = true
			table.insert(out, norm)
		end
	end

	local primary = get_primary_api_base()
	if active_mirror_override then
		push_base(active_mirror_override)
	end
	push_base(primary)

	if is_loopback_base(primary) then
		return out
	end

	local raw_fallbacks = opvs.storage.get("fallback_mirrors")
	local fallback_str = if type(raw_fallbacks) == "string" then raw_fallbacks else DEFAULT_FALLBACK_MIRRORS
	for part in string.gmatch(fallback_str, "[^,;\r\n]+") do
		push_base(part)
	end

	return out
end

local function get_oauth_app_name(): string
	return str_or(opvs.storage.get("oauth_app_name"), DEFAULT_OAUTH_APP_NAME)
end

local function get_oauth_client_creds(): (string?, string?)
	local cid = str_or(opvs.storage.get("oauth_client_id"), "")
	if cid == "" then
		return nil, nil
	end
	local csec = str_or(opvs.storage.get("oauth_client_secret"), "")
	return cid, (if csec ~= "" then csec else nil)
end

local function get_watch_threshold(): number
	local raw = opvs.storage.get("watch_threshold")
	local pct = tonumber(raw)
	if pct and pct >= 50 and pct <= 99 then
		return pct / 100.0
	end
	return DEFAULT_WATCH_THRESHOLD
end

local function is_auto_bind_enabled(): boolean
	local raw = opvs.storage.get("auto_bind")
	if type(raw) == "boolean" then
		return raw
	end
	return true
end

local function get_cf_cookie(): string?
	local raw = str_or(opvs.storage.get("cf_cookie"), "")
	if raw == "" then
		return nil
	end
	return raw
end

local function get_auth(): (string?, number?, string?)
	local token = str_or(opvs.storage.get("oauth_token"), "")
	if token == "" then
		return nil, nil, nil
	end
	local uid = tonumber(opvs.storage.get("user_id"))
	local nick = str_or(opvs.storage.get("user_nickname"), "")
	return token, uid, (if nick ~= "" then nick else nil)
end

local function has_any_auth(): boolean
	local token = get_auth()
	if token then
		return true
	end
	return str_or(opvs.storage.get("oauth_refresh_token"), "") ~= ""
end

local function clear_auth_tokens()
	pcall(function()
		opvs.storage.remove("oauth_token")
		opvs.storage.remove("oauth_refresh_token")
		opvs.storage.remove("oauth_expires_at")
		opvs.storage.remove("oauth_pkce_verifier")
		opvs.storage.remove("user_id")
		opvs.storage.remove("user_nickname")
	end)
	pending_pkce_verifier = nil
end

local function load_diary(): { [string]: any }
	local raw = opvs.storage.get("diary")
	if type(raw) == "table" then
		return raw
	end
	return {}
end

local function save_diary(diary: { [string]: any })
	pcall(function()
		opvs.storage.set("diary", diary)
	end)
end

local function load_folder_bindings(): { [string]: string }
	local raw = opvs.storage.get("folder_bindings")
	if type(raw) == "table" then
		return raw
	end
	return {}
end

local function save_folder_bindings(bindings: { [string]: string })
	pcall(function()
		opvs.storage.set("folder_bindings", bindings)
	end)
end

local function load_ignored_hosts(): { [string]: boolean }
	local raw = opvs.storage.get("ignored_hosts")
	if type(raw) == "table" then
		return raw
	end
	return {}
end

local function save_ignored_hosts(hosts: { [string]: boolean })
	pcall(function()
		opvs.storage.set("ignored_hosts", hosts)
	end)
end

local function load_user_list(): { [string]: any }
	local raw = opvs.storage.get("user_list")
	if type(raw) == "table" then
		return raw
	end
	return {}
end

local function save_user_list(list: { [string]: any })
	pcall(function()
		opvs.storage.set("user_list", list)
	end)
end

local function sorted_diary_entries(diary: { [string]: any }): { any }
	local list = {}
	for k, entry in pairs(diary) do
		if type(entry) == "table" then
			entry.key = str_or(entry.key, tostring(k))
			table.insert(list, entry)
		end
	end
	table.sort(list, function(a, b)
		local ta = num_or(a.updated_at, 0)
		local tb = num_or(b.updated_at, 0)
		if ta ~= tb then
			return ta > tb
		end
		return str_or(a.title, "") < str_or(b.title, "")
	end)
	return list
end

local function make_diary_key(title: string, season: number?): string
	local norm = utf8_lower(trim(title))
	norm = string.gsub(norm, "[%p]+", " ")
	norm = string.gsub(norm, "%s+", " ")
	norm = trim(norm)
	if norm == "" then
		return ""
	end
	if season and season > 1 then
		return norm .. "#s" .. tostring(season)
	end
	return norm
end

-- ── Классификация веб-сайтов и аниме-балансеров (iframe player_host) ─────────

local NON_ANIME_DOMAINS = {
	"youtube.com",
	"youtu.be",
	"twitch.tv",
	"netflix.com",
	"spotify.com",
	"kinopoisk.ru",
	"vk.com",
	"vk.ru",
	"vkvideo.ru",
	"rutube.ru",
	"dzen.ru",
	"yandex.ru",
	"ya.ru",
	"ok.ru",
	"ivi.ru",
	"okko.tv",
	"wink.ru",
	"kion.ru",
	"premier.one",
	"start.ru",
	"amediateka.ru",
	"more.tv",
	"primevideo.com",
	"amazon.com",
	"disneyplus.com",
	"hbomax.com",
	"max.com",
	"tv.apple.com",
	"hulu.com",
	"peacocktv.com",
	"paramountplus.com",
	"kick.com",
	"vimeo.com",
	"dailymotion.com",
	"tiktok.com",
	"instagram.com",
	"x.com",
	"twitter.com",
	"reddit.com",
	"discord.com",
	"t.me",
	"telegram.org",
	"facebook.com",
	"boosty.to",
	"patreon.com",
	"soundcloud.com",
	"bandcamp.com",
	"deezer.com",
	"tidal.com",
	"shikimori.io",
	"shikimori.co",
	"shikimori.one",
	"shiki.one",
	"myanimelist.net",
	"anilist.co",
}

local KNOWN_ANIME_HOST_KEYWORDS = {
	"anime",
	"yummy-ani",
	"yummyani",
	"anilibria",
	"aniliberty",
	"anilib",
	"anidub",
	"anistar",
	"anixart",
	"aniwatch",
	"aniwave",
	"anidream",
	"anikuru",
	"aniboom",
	"jut.su",
	"crunchyroll",
	"hidive",
	"wakanim",
	"sovetromantica",
	"shiza-project",
	"dreamerscast",
	"miruro",
	"vost.pw",
	"shikivideo",
}

local ANIME_PLAYER_HOST_KEYWORDS = {
	"kodik",
	"aniqit",
	"aniboom",
	"sovetromantica",
	"anilibria",
	"aniliberty",
	"anilib",
	"animevost",
	"vost.pw",
	"shikivideo",
	"anivideo",
	"dreamerscast",
	"shiza",
	"yummy",
	"animego",
	"jut.su",
	"crunchyroll",
	"hidive",
}

local ANIME_CONTEXT_MARKERS = {
	"аниме",
	"anime",
	"anilibria",
	"anidub",
	"shiza",
	"kodik",
	"sovetromantica",
	"dreamcast",
	"crunchyroll",
	"eng sub",
	"rus sub",
	"онгоинг",
}

local function extract_url_host(uri: string): string
	local rest = string.match(trim(uri), "^[Hh][Tt][Tt][Pp][Ss]?://([^/%?#]+)")
	if not rest then
		return ""
	end
	local host = string.match(rest, "([^@]+)$") or rest
	host = string.gsub(host, ":%d+$", "")
	host = string.lower(host)
	host = string.gsub(host, "^www%.", "")
	host = string.gsub(host, "^m%.", "")
	return host
end

local function host_matches(host: string, domain: string): boolean
	if host == "" or domain == "" then
		return false
	end
	if host == domain then
		return true
	end
	local suffix = "." .. domain
	return #host > #suffix and string.sub(host, -#suffix) == suffix
end

local function is_non_anime_host(host: string): boolean
	if host == "" then
		return true
	end
	for _, domain in ipairs(NON_ANIME_DOMAINS) do
		if host_matches(host, domain) then
			return true
		end
	end
	local primary = get_primary_api_base()
	if not is_loopback_base(primary) then
		local shiki_host = extract_url_host(primary)
		if shiki_host ~= "" and host_matches(host, shiki_host) then
			return true
		end
	end
	return false
end

local function is_known_anime_host(host: string): boolean
	if host == "" then
		return false
	end
	for _, kw in ipairs(KNOWN_ANIME_HOST_KEYWORDS) do
		if string.find(host, kw, 1, true) then
			return true
		end
	end
	return false
end

local function is_anime_player_host(player_host: string): boolean
	local h = string.lower(trim(player_host))
	if h == "" then
		return false
	end
	for _, kw in ipairs(ANIME_PLAYER_HOST_KEYWORDS) do
		if string.find(h, kw, 1, true) then
			return true
		end
	end
	return false
end

local function is_host_ignored(host: string): boolean
	if host == "" then
		return false
	end
	local ignored = load_ignored_hosts()
	return ignored[host] == true
end

local function has_anime_context(uri: string, raw_title: string): boolean
	local title_low = utf8_lower(raw_title)
	local uri_low = string.lower(uri)
	for _, marker in ipairs(ANIME_CONTEXT_MARKERS) do
		if string.find(title_low, marker, 1, true) or string.find(uri_low, marker, 1, true) then
			return true
		end
	end
	return false
end

local function normalize_web_compare_url(uri: string): string
	local s = trim(uri)
	if s == "" then
		return ""
	end
	s = string.gsub(s, "#.*$", "")
	local scheme, authority, rest = string.match(s, "^([Hh][Tt][Tt][Pp][Ss]?)://([^/%?]+)(.*)$")
	if not scheme or not authority then
		return string.lower(s)
	end
	local auth_low = string.lower(authority)
	auth_low = string.gsub(auth_low, "^www%.", "")
	local path, query = string.match(rest or "", "^([^%?]*)(.*)$")
	path = string.gsub(path or "", "/+$", "")
	return string.lower(scheme) .. "://" .. auth_low .. path .. (query or "")
end

-- ── Парсер имени файла, родительской папки и заголовков веб-страниц ──────────

local GENERIC_DIRS = {
	["anime"] = true,
	["аниме"] = true,
	["video"] = true,
	["videos"] = true,
	["видео"] = true,
	["downloads"] = true,
	["загрузки"] = true,
	["desktop"] = true,
	["рабочий стол"] = true,
	["movies"] = true,
	["фильмы"] = true,
	["series"] = true,
	["сериалы"] = true,
	["opvs"] = true,
	["tv"] = true,
	["bd"] = true,
	["bdrip"] = true,
	["webrip"] = true,
	["sub"] = true,
	["subs"] = true,
	["dub"] = true,
	["rus"] = true,
	["eng"] = true,
	["jpn"] = true,
	["raw"] = true,
	["ova"] = true,
	["specials"] = true,
	["1080p"] = true,
	["720p"] = true,
	["2160p"] = true,
	["4k"] = true,
}

local TECH_TOKEN_SET = {
	["2160p"] = true,
	["1440p"] = true,
	["1080p"] = true,
	["720p"] = true,
	["576p"] = true,
	["480p"] = true,
	["4k"] = true,
	["uhd"] = true,
	["fhd"] = true,
	["bdrip"] = true,
	["bdremux"] = true,
	["bluray"] = true,
	["blu-ray"] = true,
	["webrip"] = true,
	["web-dl"] = true,
	["webdl"] = true,
	["hdtv"] = true,
	["dvdrip"] = true,
	["hevc"] = true,
	["x265"] = true,
	["x264"] = true,
	["h265"] = true,
	["h264"] = true,
	["av1"] = true,
	["10bit"] = true,
	["8bit"] = true,
	["flac"] = true,
	["aac"] = true,
	["ac3"] = true,
	["opus"] = true,
	["multi"] = true,
	["rus"] = true,
	["jpn"] = true,
	["eng"] = true,
	["sub"] = true,
	["dub"] = true,
	["raw"] = true,
	["anilibria"] = true,
	["anidub"] = true,
	["shiza"] = true,
	["kodik"] = true,
	["subsplease"] = true,
	["erai-raws"] = true,
}

local WEB_SITE_TAIL_MARKERS = {
	"yummyanime",
	"yummy-ani",
	"yummyani",
	"animego",
	"anilibria",
	"animevost",
	"jut.su",
	"anidub",
	"animejoy",
	"shikimori",
	"hianime",
	"aniwatch",
	"crunchyroll",
	"youtube",
	"netflix",
	"twitch",
	"кинопоиск",
	"kinopoisk",
	"hdrezka",
	"okko",
	"wink",
	"vk видео",
	"vk video",
	"rutube",
	"смотреть онлайн",
	"бесплатно",
	"в хорошем качестве",
}

local function split_path_segments(uri: string): { string }
	local clean = string.gsub(uri, "\\", "/")
	local parts = {}
	for seg in string.gmatch(clean, "[^/]+") do
		if seg ~= "" and not string.match(seg, "^%a:$") then
			table.insert(parts, seg)
		end
	end
	return parts
end

local function strip_extension(filename: string): string
	return (string.gsub(filename, "%.[^%.]+$", ""))
end

local function strip_release_noise(raw: string): string
	local s = raw
	s = string.gsub(s, "\226\128\147", "-")
	s = string.gsub(s, "\226\128\148", "-")
	s = string.gsub(s, "%[[^%]]*%]", " ")
	s = string.gsub(s, "%([^%)]*%)", " ")
	s = string.gsub(s, "%{[^%}]*%}", " ")
	s = string.gsub(s, "_", " ")
	s = string.gsub(s, "%.(%S)", " %1")
	s = string.gsub(s, "%.$", "")

	local tokens = {}
	for tok in string.gmatch(s, "%S+") do
		local low = utf8_lower(tok)
		if not TECH_TOKEN_SET[low] then
			table.insert(tokens, tok)
		end
	end

	local joined = table.concat(tokens, " ")
	joined = string.gsub(joined, "^[%s%-%.]+", "")
	joined = string.gsub(joined, "[%s%-%.]+$", "")
	return trim(joined)
end

local function is_plausible_episode(n: number?): boolean
	if not n then
		return false
	end
	if n < 1 or n > 1999 then
		return false
	end
	if n == 480 or n == 720 or n == 1080 or n == 1440 or n == 2160 then
		return false
	end
	if n >= 1980 and n <= 2035 then
		return false
	end
	return true
end

local function extract_season_from_text(text: string): (number?, string)
	local low = utf8_lower(text)
	local s_num = string.match(low, "%f[%w]s(%d%d?)%f[%W]")
		or string.match(low, "season%s*(%d%d?)")
		or string.match(low, "(%d%d?)%a%a%s+season")
		or string.match(low, "сезон%s*(%d%d?)")
		or string.match(low, "(%d%d?)%s*сезон")
	local season = tonumber(s_num)
	if not season or season < 1 or season > 20 then
		return nil, text
	end

	local cleaned = text
	cleaned = string.gsub(cleaned, "[Ss][Ee][Aa][Ss][Oo][Nn]%s*%d%d?", " ")
	cleaned = string.gsub(cleaned, "%d%d?%a%a%s+[Ss][Ee][Aa][Ss][Oo][Nn]", " ")
	cleaned = string.gsub(cleaned, "%f[%w][Ss]%d%d?%f[%W]", " ")
	cleaned = string.gsub(cleaned, "Сезон%s*%d%d?", " ")
	cleaned = string.gsub(cleaned, "сезон%s*%d%d?", " ")
	cleaned = string.gsub(cleaned, "СЕЗОН%s*%d%d?", " ")
	cleaned = string.gsub(cleaned, "%d%d?%s*Сезон", " ")
	cleaned = string.gsub(cleaned, "%d%d?%s*сезон", " ")
	cleaned = string.gsub(cleaned, "%d%d?%s*СЕЗОН", " ")
	cleaned = string.gsub(cleaned, "%s+", " ")
	cleaned = string.gsub(cleaned, "[%s%-]+$", "")
	return season, trim(cleaned)
end

local function is_generic_folder_name(folder: string): boolean
	local cleaned = strip_release_noise(folder)
	local _, without_season = extract_season_from_text(cleaned)
	local low = utf8_lower(trim(without_season))
	if low == "" then
		return true
	end
	return GENERIC_DIRS[low] == true
end

local function extract_web_container_key(uri: string): string?
	local clean = trim(uri)
	local rest = string.match(clean, "^[Hh][Tt][Tt][Pp][Ss]?://(.+)$")
	if not rest or rest == "" then
		return nil
	end
	rest = string.gsub(rest, "#.*$", "")
	rest = string.gsub(rest, "%?.*$", "")
	rest = string.gsub(rest, "/+$", "")
	local host, path = string.match(rest, "^([^/]+)(/.*)$")
	if not host then
		return nil
	end
	host = string.lower(host)
	host = string.gsub(host, "^www%.", "")
	host = string.gsub(host, "^m%.", "")
	if is_non_anime_host(host) then
		return nil
	end
	local p = string.lower(path)
	-- Убираем хвостовой сегмент конкретной серии (/episode-1.html, /seriya-5, /ep-12)
	p = string.gsub(p, "/episode[%-%._]?%d+[^/]*$", "")
	p = string.gsub(p, "/seriya[%-%._]?%d+[^/]*$", "")
	p = string.gsub(p, "/ep[%-%._]?%d+[^/]*$", "")
	p = string.gsub(p, "/+$", "")
	if p == "" or p == "/" then
		return nil
	end
	return "web:" .. host .. p
end

local function extract_folder_key(uri: string): string?
	if is_web_uri(uri) then
		local container = extract_web_container_key(uri)
		if container then
			return container
		end
		local norm = normalize_web_compare_url(uri)
		if norm ~= "" then
			return "url:" .. norm
		end
		return nil
	end
	local clean = string.gsub(trim(uri), "\\", "/")
	local parent = string.match(clean, "^(.+)/[^/]+$")
	if not parent or parent == "" then
		return nil
	end
	local leaf = string.match(parent, "([^/]+)$") or ""
	if leaf == "" or string.match(leaf, "^%a:$") then
		return nil
	end
	if is_generic_folder_name(leaf) then
		return nil
	end
	return utf8_lower(parent)
end

local function lookup_binding_key(uri: string, folder_bindings: { [string]: string }): (string?, string?)
	if is_web_uri(uri) then
		local norm = normalize_web_compare_url(uri)
		local exact_slot = if norm ~= "" then ("url:" .. norm) else nil
		if exact_slot and type(folder_bindings[exact_slot]) == "string" and folder_bindings[exact_slot] ~= "" then
			return folder_bindings[exact_slot], exact_slot
		end
		local container_slot = extract_web_container_key(uri)
		if
			container_slot
			and type(folder_bindings[container_slot]) == "string"
			and folder_bindings[container_slot] ~= ""
		then
			return folder_bindings[container_slot], container_slot
		end
		return nil, container_slot or exact_slot
	end

	local folder_slot = extract_folder_key(uri)
	if folder_slot and type(folder_bindings[folder_slot]) == "string" and folder_bindings[folder_slot] ~= "" then
		return folder_bindings[folder_slot], folder_slot
	end
	return nil, folder_slot
end

local function strip_web_title_boilerplate(raw_title: string): string
	local s = trim(raw_title)
	if s == "" then
		return ""
	end
	s = string.gsub(s, "\226\128\147", "-")
	s = string.gsub(s, "\226\128\148", "-")

	-- Режем хвостовые куски после " | " или " - ", если там домен / название сайта
	local parts = {}
	local work = string.gsub(s, "%s+|%s+", "\n")
	work = string.gsub(work, "%s+%-%s+", "\n")
	for chunk in string.gmatch(work, "[^\n]+") do
		local c = trim(chunk)
		if c ~= "" then
			table.insert(parts, c)
		end
	end
	while #parts > 1 do
		local last_low = utf8_lower(parts[#parts])
		local is_site_tail = false
		for _, marker in ipairs(WEB_SITE_TAIL_MARKERS) do
			if string.find(last_low, marker, 1, true) then
				is_site_tail = true
				break
			end
		end
		if is_site_tail then
			table.remove(parts)
		else
			break
		end
	end
	s = table.concat(parts, " - ")

	local low = utf8_lower(s)
	local prefixes = {
		"смотреть аниме ",
		"смотреть онлайн аниме ",
		"смотреть онлайн ",
		"смотреть ",
		"аниме ",
		"watch ",
	}
	for _, pref in ipairs(prefixes) do
		if string.sub(low, 1, #pref) == pref then
			s = trim(string.sub(s, #pref + 1))
			low = utf8_lower(s)
		end
	end

	local cuts = {
		" смотреть онлайн",
		" бесплатно в хорошем",
		" в хорошем качестве",
		" в озвучке",
		" онлайн бесплатно",
		" онлайн",
		" english sub",
		" eng sub",
	}
	for _, phrase in ipairs(cuts) do
		local idx = string.find(low, phrase, 1, true)
		if idx and idx > 2 then
			s = trim(string.sub(s, 1, idx - 1))
			low = utf8_lower(s)
		end
	end

	s = string.gsub(s, "[%s%-%|:,]+$", "")
	return trim(s)
end

local function extract_ep_from_web_url(uri: string): number?
	local low = string.lower(uri)
	local cap = string.match(low, "[/&%?_%-]episode[=%-_/]?(%d%d?%d?%d?)")
		or string.match(low, "[/&%?_%-]seriya[=%-_/]?(%d%d?%d?%d?)")
		or string.match(low, "[/&%?_%-]ep[=%-_](%d%d?%d?%d?)")
		or string.match(low, "[/&%?]e=(%d%d?%d?%d?)")
	local n = tonumber(cap)
	if is_plausible_episode(n) then
		return n
	end
	return nil
end

local function extract_ep_and_title(clean: string): (string, number?, number?)
	-- 1. Формат S01E05 / s2e12
	local before_se, s_str, e_str = string.match(clean, "^(.-)[Ss](%d%d?)[EeXx](%d%d?%d?%d?)")
	if e_str then
		local ep = tonumber(e_str)
		local sn = tonumber(s_str)
		if is_plausible_episode(ep) then
			return trim(string.gsub(before_se or "", "[%s%-]+$", "")), sn, ep
		end
	end

	-- 2. Формат 1x05
	local before_x, xs_str, xe_str = string.match(clean, "^(.-)%f[%d](%d%d?)[xX](%d%d?%d?)%f[%D]")
	if xe_str then
		local ep = tonumber(xe_str)
		local sn = tonumber(xs_str)
		if is_plausible_episode(ep) then
			return trim(string.gsub(before_x or "", "[%s%-]+$", "")), sn, ep
		end
	end

	-- 3. Формат Episode 05 / Ep 05 / E05 / Серия 05 / Сер. 05 / 05 серия
	local low = utf8_lower(clean)
	local ep_patterns = {
		"episode%s*[#%-_%.]?%s*(%d%d?%d?%d?)",
		"%f[%w]ep%.?%s*[#%-_]?%s*(%d%d?%d?%d?)",
		"%f[%w]e(%d%d%d?)%f[%D]",
		"серия%s*[#%-_%.]?%s*(%d%d?%d?%d?)",
		"сер%.?%s*[#%-_]?%s*(%d%d?%d?%d?)",
		"(%d%d?%d?%d?)%s+серия",
		"(%d%d?%d?%d?)%s+серию",
	}
	for _, pat in ipairs(ep_patterns) do
		local st_idx, _, cap = string.find(low, pat)
		if st_idx and cap then
			local ep = tonumber(cap)
			if is_plausible_episode(ep) then
				local title_part = string.sub(clean, 1, st_idx - 1)
				title_part = string.gsub(title_part, "[%s%-#]+$", "")
				return trim(title_part), nil, ep
			end
		end
	end

	-- 4. Классический фансаб: "Title - 05" / "Title - 05v2" / "Title - 05 END"
	local before_dash, dash_ep = string.match(clean, "^(.-)%s+%-%s+(%d%d?%d?%d?)[vV]?%d?%f[%W]")
	if dash_ep then
		local ep = tonumber(dash_ep)
		if is_plausible_episode(ep) then
			return trim(before_dash or ""), nil, ep
		end
	end

	-- 5. Файл называется просто номером серии: "05" или "05 - Название серии"
	local lead_ep = string.match(clean, "^(%d%d?%d?%d?)[vV]?%d?$")
		or string.match(clean, "^(%d%d?%d?%d?)[vV]?%d?%s+%-%s+")
	if lead_ep then
		local ep = tonumber(lead_ep)
		if is_plausible_episode(ep) then
			return "", nil, ep
		end
	end

	-- 6. Число в самом конце строки: "Title 042"
	local before_tail, tail_ep = string.match(clean, "^(.-)%s+(%d%d?%d?%d?)[vV]?%d?$")
	if tail_ep then
		local ep = tonumber(tail_ep)
		if is_plausible_episode(ep) then
			return trim(before_tail or ""), nil, ep
		end
	end

	return clean, nil, nil
end

local function parse_media_info(uri: string, fallback_title: string): (string, number?, number?)
	if is_web_uri(uri) then
		local cleaned_web = strip_web_title_boilerplate(fallback_title)
		cleaned_web = strip_release_noise(cleaned_web)
		local title, season, episode = extract_ep_and_title(cleaned_web)
		if not episode then
			episode = extract_ep_from_web_url(uri)
		end
		if not season and title ~= "" then
			local sn, stripped = extract_season_from_text(title)
			if sn then
				season = sn
				title = stripped
			end
		end
		if not season and title ~= "" then
			local base_part, s_tail = string.match(title, "^(.-)%s+(%d)$")
			local sn = tonumber(s_tail)
			if base_part and #trim(base_part) >= 3 and sn and sn >= 2 and sn <= 9 then
				season = sn
				title = trim(base_part)
			end
		end
		return trim(title), season, episode
	end

	local segs = split_path_segments(uri)
	local filename = if #segs > 0 then segs[#segs] else fallback_title
	local stem = strip_extension(filename)
	local clean_stem = strip_release_noise(stem)

	local title, season, episode = extract_ep_and_title(clean_stem)

	if not season and title ~= "" then
		local sn, stripped = extract_season_from_text(title)
		if sn then
			season = sn
			title = stripped
		end
	end

	if title == "" and #segs >= 2 then
		for idx = #segs - 1, math.max(1, #segs - 3), -1 do
			local folder = segs[idx]
			local clean_folder = strip_release_noise(folder)
			local folder_season, folder_title = extract_season_from_text(clean_folder)
			if folder_season and not season then
				season = folder_season
			end
			if not is_generic_folder_name(folder) and trim(folder_title) ~= "" then
				title = trim(folder_title)
				break
			end
		end
	end

	if title == "" then
		title = strip_release_noise(strip_extension(fallback_title))
	end

	return trim(title), season, episode
end

-- ── Умный скоринг сезонов и Слой 1 (мгновенный локальный матч по списку) ────

local function normalize_title_for_match(raw: string): string
	local s = utf8_lower(trim(raw))
	s = string.gsub(s, "×", "x")
	s = string.gsub(s, "[%p]+", " ")
	s = string.gsub(s, "%s+", " ")
	return trim(s)
end

local function detect_candidate_season(anime: any): number?
	local texts = { str_or(anime.name, ""), str_or(anime.russian, "") }
	for _, txt in ipairs(texts) do
		if txt ~= "" then
			local sn = extract_season_from_text(txt)
			if sn and sn > 1 then
				return sn
			end
			local low = utf8_lower(txt)
			local tail = string.match(low, "%s+(%d%d?)$")
			if tail then
				local n = tonumber(tail)
				if n and n >= 2 and n <= 12 then
					return n
				end
			end
			if string.match(low, "%s+iv$") then
				return 4
			elseif string.match(low, "%s+iii$") then
				return 3
			elseif string.match(low, "%s+ii$") then
				return 2
			end
		end
	end
	return nil
end

local function strip_season_for_compare(raw: string): string
	local _, without_s = extract_season_from_text(raw)
	local norm = normalize_title_for_match(without_s)
	norm = string.gsub(norm, "%s+iv$", "")
	norm = string.gsub(norm, "%s+iii$", "")
	norm = string.gsub(norm, "%s+ii$", "")
	norm = string.gsub(norm, "%s+%d$", "")
	return trim(norm)
end

local function titles_closely_match(q_norm: string, cand_norm: string): number
	if q_norm == "" or cand_norm == "" then
		return 0
	end
	if q_norm == cand_norm then
		return 100
	end
	local min_len = math.min(#q_norm, #cand_norm)
	local max_len = math.max(#q_norm, #cand_norm)
	-- Защита от ложных совпадений коротких слов ("one" vs "one piece")
	if min_len >= 5 and (min_len / max_len) >= 0.60 then
		if string.find(cand_norm, q_norm, 1, true) or string.find(q_norm, cand_norm, 1, true) then
			return 75
		end
	end
	return 0
end

local function prepare_user_list_index(): { any }
	local user_list = load_user_list()
	local index = {}
	for _, item in pairs(user_list) do
		if type(item) == "table" and tonumber(item.shiki_id) then
			table.insert(index, {
				item = item,
				en_norm = strip_season_for_compare(str_or(item.name, "")),
				ru_norm = strip_season_for_compare(str_or(item.russian, "")),
				cand_s = detect_candidate_season(item) or 1,
				status = str_or(item.status, ""),
			})
		end
	end
	return index
end

local function find_user_list_match(parsed_title: string, season: number?, preloaded_index: { any }?): any?
	local q_norm = normalize_title_for_match(parsed_title)
	if #q_norm < 3 then
		return nil
	end
	local index = preloaded_index or prepare_user_list_index()
	local target_s = if season and season > 1 then season else 1
	local best = nil
	local best_score = 69

	for _, row in ipairs(index) do
		local t_score = math.max(
			titles_closely_match(q_norm, row.en_norm),
			titles_closely_match(q_norm, row.ru_norm)
		)
		if t_score > 0 and row.cand_s == target_s then
			local sc = t_score + 50
			if row.status == "watching" or row.status == "rewatching" then
				sc += 25
			elseif row.status == "planned" then
				sc += 10
			end
			if sc > best_score then
				best_score = sc
				best = row.item
			end
		end
	end
	return best
end

local function upsert_user_list_cache(
	shiki_id: number,
	name: string,
	russian: string,
	url: string,
	total_episodes: number,
	watched_ep: number,
	status: string,
	rate_id: number?
)
	if shiki_id <= 0 then
		return
	end
	local list = load_user_list()
	local id_key = tostring(shiki_id)
	local prev = list[id_key]
	local entry = if type(prev) == "table" then prev else {}
	entry.shiki_id = shiki_id
	if name ~= "" and str_or(entry.name, "") == "" then
		entry.name = name
	end
	if russian ~= "" and str_or(entry.russian, "") == "" then
		entry.russian = russian
	end
	if url ~= "" then
		entry.url = url
	end
	if total_episodes > 0 then
		entry.episodes = total_episodes
	end
	entry.watched = math.max(0, math.floor(watched_ep))
	if status ~= "" then
		entry.status = status
	end
	if rate_id and rate_id > 0 then
		entry.rate_id = math.floor(rate_id)
	end
	list[id_key] = entry
	save_user_list(list)
end

local function apply_user_list_match_to_diary(key: string, parsed_title: string, season: number?, ul_item: any)
	if key == "" or type(ul_item) ~= "table" then
		return
	end
	local shiki_id = math.floor(num_or(ul_item.shiki_id, 0))
	if shiki_id <= 0 then
		return
	end
	local orig_name = str_or(ul_item.name, "")
	local display = str_or(ul_item.russian, str_or(orig_name, parsed_title))
	local remote_ep = math.floor(num_or(ul_item.watched, 0))
	local total_ep = math.floor(num_or(ul_item.episodes, 0))
	local rate_id = tonumber(ul_item.rate_id)

	local diary = load_diary()
	local entry = diary[key]
	local changed = false
	if type(entry) ~= "table" then
		entry = {
			key = key,
			title = parsed_title,
			season = season,
			episode = remote_ep,
			last_episode = remote_ep,
			synced_episode = remote_ep,
			shiki_id = shiki_id,
			shiki_orig_name = orig_name,
			shiki_name = display,
			shiki_url = str_or(ul_item.url, ""),
			total_episodes = total_ep,
			rate_id = rate_id,
			updated_at = now_unix(),
		}
		diary[key] = entry
		changed = true
	else
		if not tonumber(entry.shiki_id) then
			entry.shiki_id = shiki_id
			entry.shiki_orig_name = orig_name
			entry.shiki_name = display
			if str_or(ul_item.url, "") ~= "" then
				entry.shiki_url = str_or(ul_item.url, "")
			end
			if total_ep > 0 then
				entry.total_episodes = total_ep
			end
			changed = true
		elseif str_or(entry.shiki_orig_name, "") == "" and orig_name ~= "" then
			entry.shiki_orig_name = orig_name
			changed = true
		end
		if rate_id and not tonumber(entry.rate_id) then
			entry.rate_id = math.floor(rate_id)
			changed = true
		end
		local cur_ep = math.floor(num_or(entry.episode, 0))
		if remote_ep > cur_ep then
			entry.episode = remote_ep
			entry.synced_episode = remote_ep
			changed = true
		end
	end
	if changed then
		save_diary(diary)
	end
end

local function is_web_session_allowed(
	uri: string,
	raw_title: string,
	parsed_title: string,
	key: string,
	player_host: string,
	has_manual_binding: boolean,
	has_list_match: boolean
): boolean
	-- Ручная привязка страницы или совпадение с личным списком Shikimori (Слой 1) работают ВЕЗДЕ (в т.ч. Netflix/VK/YouTube).
	if has_manual_binding or has_list_match then
		return true
	end
	local host = extract_url_host(uri)
	if host == "" or is_non_anime_host(host) or is_host_ignored(host) then
		return false
	end
	-- Слой 2: аниме-балансер в iframe (Kodik / AniBoom / AniLibria и др.) — 100% аниме даже на безымянном зеркале.
	if is_anime_player_host(player_host) then
		return parsed_title ~= ""
	end
	if is_known_anime_host(host) then
		return parsed_title ~= ""
	end
	if parsed_title == "" then
		return false
	end
	if has_anime_context(uri, raw_title) then
		return true
	end
	if key ~= "" then
		local diary = load_diary()
		if type(diary[key]) == "table" then
			return true
		end
	end
	return false
end

local function score_anime_candidate(query_title: string, wanted_season: number?, anime: any): number
	local q_norm = normalize_title_for_match(query_title)
	if #q_norm < 3 then
		return -1000
	end

	local cand_en = normalize_title_for_match(str_or(anime.name, ""))
	local cand_ru = normalize_title_for_match(str_or(anime.russian, ""))
	local matched = false
	local score = 0

	if q_norm == cand_en or q_norm == cand_ru then
		matched = true
		score += 100
	elseif (cand_en ~= "" and (string.find(cand_en, q_norm, 1, true) or string.find(q_norm, cand_en, 1, true)))
		or (cand_ru ~= "" and (string.find(cand_ru, q_norm, 1, true) or string.find(q_norm, cand_ru, 1, true)))
	then
		matched = true
		score += 70
	end

	if not matched then
		return -1000
	end

	local kind = string.upper(str_or(anime.kind, ""))
	if kind == "TV" then
		score += 40
	elseif kind == "MOVIE" or kind == "SPECIAL" or kind == "OVA" or kind == "CM" or kind == "PV" then
		score -= 70
	end

	local cand_season = detect_candidate_season(anime)
	local target_s = if wanted_season and wanted_season > 1 then wanted_season else 1

	if target_s > 1 then
		if cand_season == target_s then
			score += 220
		elseif cand_season == nil then
			score -= 180
		else
			score -= 220
		end
	else
		if cand_season == nil or cand_season == 1 then
			score += 80
		else
			score -= 160
		end
	end

	return score
end

local function choose_best_anime_match(query_title: string, season: number?, results: { any }): any?
	local best = nil
	local best_score = 49
	for _, anime in ipairs(results) do
		local sc = score_anime_candidate(query_title, season, anime)
		if sc > best_score then
			best_score = sc
			best = anime
		end
	end
	return best
end

-- ── HTTP-клиент Shikimori API + OAuth2 refresh_token + авто-фейловер зеркал ─

local function shiki_headers(
	base_url: string,
	with_auth: boolean,
	content_type: string?,
	force_app_ua: boolean?
): { [string]: string }
	local use_app_ua = with_auth or (force_app_ua == true)
	local hdrs: { [string]: string } = {
		["User-Agent"] = if use_app_ua then get_oauth_app_name() else BROWSER_USER_AGENT,
		["Accept"] = "application/json, text/plain, */*",
		["Accept-Language"] = "ru-RU,ru;q=0.9,en-US;q=0.8,en;q=0.7",
		["Referer"] = base_url .. "/",
	}
	if content_type then
		hdrs["Content-Type"] = content_type
	end
	local cookie = get_cf_cookie()
	if cookie then
		hdrs["Cookie"] = cookie
	end
	if with_auth then
		local token = get_auth()
		if token then
			hdrs["Authorization"] = "Bearer " .. token
		end
	end
	return hdrs
end

local function is_cloudflare_challenge(resp: any): boolean
	if type(resp) ~= "table" then
		return false
	end
	local hdrs = resp.headers
	if type(hdrs) == "table" then
		local mit = string.lower(tostring(hdrs["cf-mitigated"] or ""))
		if mit ~= "" then
			return true
		end
	end
	local body_low = string.lower(string.sub(tostring(resp.body or ""), 1, 2048))
	if string.find(body_low, "just a moment", 1, true)
		or string.find(body_low, "attention required! | cloudflare", 1, true)
		or string.find(body_low, "cf-browser-verification", 1, true)
		or string.find(body_low, "turnstile", 1, true)
	then
		return true
	end
	return false
end

local function save_oauth_token_pair(data: any): boolean
	if type(data) ~= "table" then
		return false
	end
	local access = str_or(data.access_token, "")
	if access == "" then
		return false
	end
	local refresh = str_or(data.refresh_token, "")
	local expires_in = math.floor(num_or(data.expires_in, 86400))
	local expires_at = now_unix() + math.max(60, expires_in)

	pcall(function()
		opvs.storage.set("oauth_token", access)
		if refresh ~= "" then
			opvs.storage.set("oauth_refresh_token", refresh)
		end
		opvs.storage.set("oauth_expires_at", expires_at)
	end)
	return true
end

local function oauth_token_post(fields: { { string } }): (any?, string?, number)
	local body_str = form_encode(fields)
	local bases = get_candidate_bases()
	local last_err = "Нет доступных доменов Shikimori"
	local last_code = 0

	for idx, base_url in ipairs(bases) do
		local ok_call, resp = pcall(function()
			return opvs.http.request({
				method = "POST",
				url = base_url .. "/oauth/token",
				headers = shiki_headers(base_url, false, "application/x-www-form-urlencoded", true),
				body = body_str,
				timeout_ms = HTTP_TIMEOUT_MS,
			})
		end)
		if ok_call and type(resp) == "table" then
			local code = num_or(resp.status, 0)
			last_code = code
			if resp.ok then
				local ok_dec, dec = pcall(function()
					return opvs.json.decode(str_or(resp.body, "{}"))
				end)
				if ok_dec and type(dec) == "table" and str_or(dec.access_token, "") ~= "" then
					if idx > 1 then
						active_mirror_override = base_url
					end
					return dec, nil, code
				end
				last_err = "Некорректный ответ /oauth/token"
			elseif code == 400 or code == 401 then
				local msg = "HTTP " .. tostring(code)
				local ok_dec, dec = pcall(function()
					return opvs.json.decode(str_or(resp.body, "{}"))
				end)
				if ok_dec and type(dec) == "table" then
					local err_desc = str_or(dec.error_description, str_or(dec.error, ""))
					if err_desc ~= "" then
						msg = err_desc
					end
				end
				return nil, msg, code
			elseif code == 403 or code >= 500 or code == 0 then
				last_err = "HTTP " .. tostring(code) .. " на " .. base_url
			else
				return nil, "HTTP " .. tostring(code), code
			end
		else
			last_err = "Ошибка сети: " .. tostring(resp)
		end
	end

	return nil, last_err, last_code
end

local function refresh_access_token(): (boolean, string?)
	local refresh_tok = str_or(opvs.storage.get("oauth_refresh_token"), "")
	if refresh_tok == "" then
		return false, "нет refresh_token"
	end
	local client_id, client_secret = get_oauth_client_creds()
	if not client_id then
		return false, "не задан OAuth Client ID"
	end

	local fields = {
		{ "grant_type", "refresh_token" },
		{ "client_id", client_id },
		{ "refresh_token", refresh_tok },
	}
	if client_secret then
		table.insert(fields, { "client_secret", client_secret })
	end

	local data, err, code = oauth_token_post(fields)
	if not data then
		if code == 400 or code == 401 then
			clear_auth_tokens()
			return false, "сессия Shikimori истекла — войди заново (" .. (err or "invalid_grant") .. ")"
		end
		return false, err or "не удалось обновить токен"
	end

	if not save_oauth_token_pair(data) then
		return false, "сервер не вернул access_token"
	end
	opvs.log.info("Shikimori access_token автоматически обновлён через refresh_token")
	return true, nil
end

local function ensure_fresh_auth(): (boolean, string?)
	local token = get_auth()
	local refresh_tok = str_or(opvs.storage.get("oauth_refresh_token"), "")
	if not token and refresh_tok == "" then
		return false, "не выполнен вход в Shikimori"
	end

	local expires_at = num_or(opvs.storage.get("oauth_expires_at"), 0)
	local need_refresh = (not token)
		or (refresh_tok ~= "" and expires_at > 0 and now_unix() >= (expires_at - TOKEN_REFRESH_LEAD_SEC))
	if need_refresh and refresh_tok ~= "" then
		return refresh_access_token()
	end
	return token ~= nil, nil
end

local function shiki_request_single(
	base_url: string,
	method: string,
	path: string,
	body_str: string?,
	with_auth: boolean
): (any?, string?, boolean, number)
	local url = base_url .. path
	local ct = if body_str ~= nil then "application/json" else nil
	local ok_call, resp = pcall(function()
		return opvs.http.request({
			method = method,
			url = url,
			headers = shiki_headers(base_url, with_auth, ct, false),
			body = body_str,
			timeout_ms = HTTP_TIMEOUT_MS,
		})
	end)

	if not ok_call or type(resp) ~= "table" then
		return nil, "Ошибка сети (" .. base_url .. "): " .. tostring(resp), true, 0
	end

	local code = num_or(resp.status, 0)
	if not resp.ok then
		if code == 401 then
			return nil, "HTTP 401: OAuth-токен недействителен или истёк", false, 401
		elseif code == 429 then
			return nil, "HTTP 429: превышен лимит запросов Shikimori", false, 429
		elseif code == 403 then
			if is_cloudflare_challenge(resp) then
				return nil, "Cloudflare 403 на " .. base_url .. " (смени зеркало или задай cf_cookie в настройках)", true, 403
			end
			return nil, "HTTP 403 на " .. base_url, true, 403
		elseif code >= 500 or code == 0 then
			return nil, "HTTP " .. tostring(code) .. " на " .. base_url, true, code
		end
		return nil, "Shikimori HTTP " .. tostring(code), false, code
	end

	local raw_body = str_or(resp.body, "")
	if raw_body == "" then
		return {}, nil, false, code
	end

	local ok_dec, decoded = pcall(function()
		return opvs.json.decode(raw_body)
	end)
	if not ok_dec then
		if is_cloudflare_challenge(resp) then
			return nil, "Cloudflare HTML-заглушка на " .. base_url, true, code
		end
		return nil, "Не JSON-ответ от " .. base_url, true, code
	end

	return decoded, nil, false, code
end

local function shiki_request(method: string, path: string, body_tbl: any?, with_auth: boolean): (any?, string?)
	if with_auth then
		local ok_auth, auth_err = ensure_fresh_auth()
		if not ok_auth then
			return nil, auth_err or "нет авторизации"
		end
	end

	local body_str: string? = nil
	if body_tbl ~= nil then
		body_str = opvs.json.encode(body_tbl)
	end

	local retried_refresh = false
	while true do
		local bases = get_candidate_bases()
		local last_err = "Нет доступных доменов Shikimori"
		local got_401 = false

		for idx, base_url in ipairs(bases) do
			local data, err, retryable, code =
				shiki_request_single(base_url, method, path, body_str, with_auth)
			if data ~= nil then
				if idx > 1 then
					active_mirror_override = base_url
					opvs.log.info("Shikimori переключён на резервное зеркало: " .. base_url)
				end
				return data, nil
			end
			last_err = err or last_err
			if code == 401 then
				got_401 = true
				break
			end
			if not retryable then
				return nil, last_err
			end
		end

		if with_auth and got_401 and not retried_refresh then
			retried_refresh = true
			local ok_ref, ref_err = refresh_access_token()
			if ok_ref then
				continue
			end
			return nil, ref_err or last_err
		end

		return nil, last_err
	end
end

local function full_shiki_url(rel_or_abs: string): string
	local clean = trim(rel_or_abs)
	if clean == "" then
		return get_api_base()
	end
	if starts_with_ci(clean, "http://") or starts_with_ci(clean, "https://") then
		return clean
	end
	if string.sub(clean, 1, 1) ~= "/" then
		clean = "/" .. clean
	end
	return get_api_base() .. clean
end

local function search_shiki_animes(query: string, limit: number): ({ any }?, string?)
	local clean = trim(query)
	if #clean < 2 then
		return {}, nil
	end

	local cache_key = utf8_lower(clean) .. ":" .. tostring(limit)
	local cached = search_cache[cache_key]
	local t_now = now_clock()
	if cached and (t_now - cached.at) < SEARCH_CACHE_TTL_SEC then
		return cached.items, nil
	end

	local lim = math.min(20, math.max(1, limit))
	local path = "/api/animes?search=" .. url_encode(clean) .. "&limit=" .. tostring(lim) .. "&order=popularity"
	local data, err = shiki_request("GET", path, nil, false)
	if not data or type(data) ~= "table" then
		return nil, err or "пустой ответ Shikimori"
	end

	local out = {}
	for _, item in ipairs(data) do
		if type(item) == "table" and tonumber(item.id) then
			local shiki_id = math.floor(num_or(item.id, 0))
			local name = str_or(item.name, "")
			local russian = str_or(item.russian, "")
			local display = if russian ~= "" then russian else name
			if display ~= "" then
				table.insert(out, {
					id = shiki_id,
					name = name,
					russian = russian,
					display = display,
					url = full_shiki_url(str_or(item.url, "/animes/" .. tostring(shiki_id))),
					kind = string.upper(str_or(item.kind, "ANIME")),
					score = str_or(item.score, ""),
					status = str_or(item.status, ""),
					episodes = math.floor(num_or(item.episodes, 0)),
					episodes_aired = math.floor(num_or(item.episodes_aired, 0)),
					aired_on = str_or(item.aired_on, ""),
				})
			end
		end
	end

	search_cache[cache_key] = {
		at = t_now,
		items = out,
	}
	return out, nil
end

local function ensure_user_id(): (number?, string?)
	local _, uid = get_auth()
	if not has_any_auth() then
		return nil, "вход в Shikimori не выполнен"
	end
	if uid and uid > 0 then
		return uid, nil
	end

	local who, err = shiki_request("GET", "/api/users/whoami", nil, true)
	if not who or type(who) ~= "table" or not tonumber(who.id) then
		return nil, err or "не удалось получить профиль Shikimori"
	end
	local resolved_id = math.floor(num_or(who.id, 0))
	local nickname = str_or(who.nickname, "user")
	pcall(function()
		opvs.storage.set("user_id", resolved_id)
		opvs.storage.set("user_nickname", nickname)
	end)
	return resolved_id, nil
end

-- Загружает пользовательский список (watching / rewatching / planned) в кэш Слоя 1.
local function pull_user_list_from_shiki(): (number, string?)
	local uid, auth_err = ensure_user_id()
	if not uid then
		return 0, auth_err
	end

	local statuses = { "watching", "rewatching", "planned" }
	local next_list: { [string]: any } = {}
	local fetched_any = false
	local total_count = 0
	local last_err: string? = nil

	for _, st_name in ipairs(statuses) do
		local path = "/api/users/"
			.. tostring(uid)
			.. "/anime_rates?limit=250&status="
			.. st_name
		local data, err = shiki_request("GET", path, nil, true)
		if type(data) == "table" then
			fetched_any = true
			for _, row in ipairs(data) do
				if type(row) == "table" and type(row.anime) == "table" and tonumber(row.anime.id) then
					local anime = row.anime
					local shiki_id = math.floor(num_or(anime.id, 0))
					if shiki_id > 0 then
						local id_key = tostring(shiki_id)
						if not next_list[id_key] then
							total_count += 1
						end
						next_list[id_key] = {
							shiki_id = shiki_id,
							rate_id = math.floor(num_or(row.id, 0)),
							name = str_or(anime.name, ""),
							russian = str_or(anime.russian, ""),
							url = full_shiki_url(str_or(anime.url, "/animes/" .. id_key)),
							episodes = math.floor(num_or(anime.episodes, 0)),
							watched = math.floor(num_or(row.episodes, 0)),
							status = str_or(row.status, st_name),
						}
					end
				end
			end
		elseif err then
			last_err = err
		end
	end

	if not fetched_any then
		return 0, last_err or "не удалось загрузить список Shikimori"
	end

	save_user_list(next_list)
	pcall(function()
		opvs.storage.set("user_list_updated_at", now_unix())
	end)
	opvs.log.info("Кэш списка Shikimori обновлён: " .. tostring(total_count) .. " тайтлов")
	return total_count, nil
end

local function push_entry_to_shiki(entry: any, force_status: string?, allow_decrease: boolean?): (boolean, string)
	local shiki_id = math.floor(num_or(entry.shiki_id, 0))
	local episode = math.floor(num_or(entry.episode, 0))
	if shiki_id <= 0 then
		return false, "тайтл не привязан к Shikimori"
	end
	if episode < 0 then
		return false, "номер серии не определён"
	end

	local uid, auth_err = ensure_user_id()
	if not uid then
		return false, auth_err or "нет авторизации"
	end

	local rate_id = tonumber(entry.rate_id)
	if not rate_id then
		local existing, get_err = shiki_request(
			"GET",
			"/api/v2/user_rates?user_id="
				.. tostring(uid)
				.. "&target_id="
				.. tostring(shiki_id)
				.. "&target_type=Anime",
			nil,
			true
		)
		if existing and type(existing) == "table" and type(existing[1]) == "table" and tonumber(existing[1].id) then
			rate_id = math.floor(num_or(existing[1].id, 0))
			entry.rate_id = rate_id
			local remote_ep = math.floor(num_or(existing[1].episodes, 0))
			if allow_decrease ~= true and remote_ep > episode then
				episode = remote_ep
				entry.episode = remote_ep
			end
		elseif get_err then
			return false, get_err
		end
	end

	local total_ep = math.floor(num_or(entry.total_episodes, 0))
	local target_status = if force_status and force_status ~= ""
		then force_status
		elseif total_ep > 0 and episode >= total_ep then "completed"
		elseif episode == 0 then "planned"
		else "watching"
	if total_ep > 0 and episode >= total_ep then
		target_status = "completed"
	end

	local resp, push_err
	if rate_id and rate_id > 0 then
		resp, push_err = shiki_request("PATCH", "/api/v2/user_rates/" .. tostring(rate_id), {
			user_rate = {
				episodes = episode,
				status = target_status,
			},
		}, true)
	else
		resp, push_err = shiki_request("POST", "/api/v2/user_rates", {
			user_rate = {
				user_id = uid,
				target_id = shiki_id,
				target_type = "Anime",
				episodes = episode,
				status = target_status,
			},
		}, true)
	end

	if not resp then
		return false, push_err or "ошибка отправки прогресса"
	end

	if type(resp) == "table" and tonumber(resp.id) then
		entry.rate_id = math.floor(num_or(resp.id, 0))
	end
	entry.synced_episode = episode
	entry.last_sync_error = nil

	upsert_user_list_cache(
		shiki_id,
		str_or(entry.shiki_orig_name, str_or(entry.title, "")),
		str_or(entry.shiki_name, ""),
		str_or(entry.shiki_url, ""),
		total_ep,
		episode,
		target_status,
		tonumber(entry.rate_id)
	)
	return true, "синхронизировано"
end

local function try_auto_bind_entry(entry: any, season: number?)
	if not is_auto_bind_enabled() then
		return
	end
	if tonumber(entry.shiki_id) then
		return
	end
	local key = str_or(entry.key, "")
	if key == "" or auto_match_tried[key] then
		return
	end
	auto_match_tried[key] = true

	local base_title = str_or(entry.title, "")
	local ul = find_user_list_match(base_title, season)
	if ul then
		entry.shiki_id = math.floor(num_or(ul.shiki_id, 0))
		entry.shiki_orig_name = str_or(ul.name, "")
		entry.shiki_name = str_or(ul.russian, str_or(ul.name, base_title))
		entry.shiki_url = str_or(ul.url, full_shiki_url("/animes/" .. tostring(entry.shiki_id)))
		entry.total_episodes = math.floor(num_or(ul.episodes, 0))
		if tonumber(ul.rate_id) then
			entry.rate_id = math.floor(num_or(ul.rate_id, 0))
		end
		return
	end

	local chosen = nil
	if season and season > 1 then
		local q_season = base_title .. " Season " .. tostring(season)
		local res_s = search_shiki_animes(q_season, 10)
		if res_s and #res_s > 0 then
			chosen = choose_best_anime_match(base_title, season, res_s)
		end
	end

	if not chosen then
		local res_base = search_shiki_animes(base_title, 15)
		if res_base and #res_base > 0 then
			chosen = choose_best_anime_match(base_title, season, res_base)
		end
	end

	if not chosen then
		return
	end

	entry.shiki_id = chosen.id
	entry.shiki_orig_name = str_or(chosen.name, "")
	entry.shiki_name = chosen.display
	entry.shiki_url = chosen.url
	entry.total_episodes = chosen.episodes
	opvs.log.info("Автопривязка Shikimori: '" .. base_title .. "' -> #" .. tostring(chosen.id) .. " (" .. chosen.display .. ")")
end

-- ── Расчёт глазиков seen/unseen для видео-строк плейлиста ────────────────────

local function resolve_uri_meta(uri: string, folder_bindings: { [string]: string }): (string, string, number?, number?, string?)
	local title, season, ep = parse_media_info(uri, "")
	local bound_key, folder_key = lookup_binding_key(uri, folder_bindings)
	local key = if bound_key then bound_key else make_diary_key(title, season)
	return key, title, season, ep, folder_key
end

local function is_uri_watched_in_diary(
	uri: string,
	diary: { [string]: any },
	folder_bindings: { [string]: string }
): boolean
	local key, title, season, ep = resolve_uri_meta(uri, folder_bindings)
	if key == "" then
		return marked_uris[uri] == true
	end
	local entry = diary[key]
	if type(entry) == "table" then
		local tracked_ep = math.floor(num_or(entry.episode, 0))
		if ep then
			return tracked_ep >= ep
		end
		return tracked_ep >= 1 and marked_uris[uri] == true
	end
	if ep and title ~= "" then
		local ul = find_user_list_match(title, season)
		if ul and math.floor(num_or(ul.watched, 0)) >= ep then
			return true
		end
	end
	return false
end

local AUDIO_EXT_SET = {
	flac = true,
	mp3 = true,
	wav = true,
	ogg = true,
	opus = true,
	m4a = true,
	aac = true,
	alac = true,
	aiff = true,
	aif = true,
	ape = true,
	wv = true,
	mpc = true,
	wma = true,
	dsf = true,
	dff = true,
	cue = true,
}

local function is_audio_uri(uri: string): boolean
	if is_web_uri(uri) then
		return false
	end
	local ext = string.match(uri, "%.([^%.\\/]+)$")
	if not ext then
		return false
	end
	return AUDIO_EXT_SET[string.lower(ext)] == true
end

local function refresh_watched()
	local diary = load_diary()
	local fb = load_folder_bindings()
	local ul_index: { any }? = nil
	local ul_match_cache: { [string]: any } = {}
	local watched = {}

	for _, uri in ipairs(last_playlist_uris) do
		if not is_audio_uri(uri) then
			local key, title, season, ep = resolve_uri_meta(uri, fb)
			local is_seen = false
			if key == "" then
				is_seen = marked_uris[uri] == true
			else
				local entry = diary[key]
				if type(entry) == "table" then
					local tracked_ep = math.floor(num_or(entry.episode, 0))
					if ep then
						is_seen = tracked_ep >= ep
					else
						is_seen = tracked_ep >= 1 and marked_uris[uri] == true
					end
				elseif ep and title ~= "" then
					local cached = ul_match_cache[key]
					if cached == nil then
						if ul_index == nil then
							ul_index = prepare_user_list_index()
						end
						local matched = find_user_list_match(title, season, ul_index)
						ul_match_cache[key] = if matched ~= nil then matched else false
						cached = ul_match_cache[key]
					end
					if type(cached) == "table" and math.floor(num_or(cached.watched, 0)) >= ep then
						is_seen = true
					end
				end
			end
			if is_seen then
				table.insert(watched, uri)
			end
		end
	end

	pcall(function()
		opvs.ui.set_watched({
			toggle_command = "toggle_uri",
			uris = watched,
		})
	end)
end

-- ── Динамическая пилюля и меню действий (PlayerBar / TopBar) ─────────────────

local function refresh_pill()
	if not current_session or current_session.parsed_title == "" then
		pcall(function()
			opvs.ui.clear_pill()
		end)
		return
	end

	local diary = load_diary()
	local entry = diary[current_session.key]
	local display = if type(entry) == "table"
		then str_or(entry.shiki_name, str_or(entry.title, current_session.parsed_title))
		else current_session.parsed_title
	local ep = current_session.episode
	local total_ep = if type(entry) == "table" then math.floor(num_or(entry.total_episodes, 0)) else 0
	local tracked_ep = if type(entry) == "table" then math.floor(num_or(entry.episode, 0)) else 0
	local is_bound = type(entry) == "table" and tonumber(entry.shiki_id) ~= nil

	local is_seen = current_session.marked
		or (not current_session.unmarked and ep ~= nil and tracked_ep >= ep)

	local ep_badge = ""
	if ep then
		if total_ep > 0 then
			ep_badge = tostring(ep) .. "/" .. tostring(total_ep)
		else
			ep_badge = tostring(ep)
		end
	elseif tracked_ep > 0 then
		if total_ep > 0 then
			ep_badge = tostring(tracked_ep) .. "/" .. tostring(total_ep)
		else
			ep_badge = tostring(tracked_ep)
		end
	else
		ep_badge = "?"
	end

	local pill_label = if current_session.season and current_session.season > 1 and (ep or tracked_ep > 0)
		then ("SH S" .. tostring(current_session.season) .. "·" .. ep_badge)
		else ("SH " .. ep_badge)

	local ep_header = if ep
		then (" — сер. " .. ep_badge)
		elseif tracked_ep > 0 then (" — сер. " .. ep_badge)
		else ""
	local header_text = (if is_seen then "✓ " else "") .. display .. ep_header
	if not is_bound then
		header_text = header_text .. " (не в списке)"
	end

	local menu = {
		{ label = header_text, enabled = false },
		{ separator = true },
	}

	if ep then
		if is_seen then
			table.insert(menu, {
				label = "Снять отметку (серия " .. tostring(ep) .. ")",
				command = "unmark_current",
				checked = true,
			})
		else
			table.insert(menu, {
				label = "Отметить серию " .. tostring(ep) .. " просмотренной",
				command = "mark_current",
				checked = false,
			})
		end
	else
		-- Для веб-плееров, где серия переключается внутри iframe без смены заголовка вкладки
		local next_ep = tracked_ep + 1
		table.insert(menu, {
			label = "Отметить +1 серию (серия " .. tostring(next_ep) .. ")",
			command = "increment_current",
			checked = false,
		})
		if tracked_ep > 0 then
			table.insert(menu, {
				label = "Откатить -1 серию (до " .. tostring(tracked_ep - 1) .. ")",
				command = "unmark_current",
				checked = false,
			})
		end
	end

	local bind_lbl = if not is_bound
		then "Добавить в «Смотрю» на Shikimori..."
		elseif current_session.is_web then "Сменить привязку страницы..."
		elseif current_session.folder_key then "Сменить привязку папки..."
		else "Сменить привязку тайтла..."
	table.insert(menu, {
		label = bind_lbl,
		command = "open_bind_dialog",
	})

	if has_any_auth() then
		table.insert(menu, {
			label = "Синхронизировать с Shikimori",
			command = "sync_all",
		})
	end

	if current_session.is_web then
		local cur_host = extract_url_host(current_session.uri)
		if cur_host ~= "" and not is_non_anime_host(cur_host) and not is_host_ignored(cur_host) then
			table.insert(menu, {
				label = "Скрыть трекер на " .. cur_host,
				command = "ignore_current_host",
			})
		end
	end

	if type(entry) == "table" and str_or(entry.shiki_url, "") ~= "" then
		table.insert(menu, { separator = true })
		table.insert(menu, {
			label = "Открыть на Shikimori",
			command = "open_current_shiki",
		})
	end

	pcall(function()
		opvs.ui.set_pill({
			label = pill_label,
			icon = if is_seen then "check" else "film",
			active = is_seen,
			menu = menu,
		})
	end)
end

-- ── Фиксация и снятие просмотра серии ────────────────────────────────────────

local function record_episode_watched(
	parsed_title: string,
	season: number?,
	episode: number,
	uri: string,
	notify: boolean,
	explicit_key: string?,
	folder_key: string?
)
	local key = str_or(explicit_key, "")
	if key == "" then
		key = make_diary_key(parsed_title, season)
	end
	if key == "" then
		return
	end

	local diary = load_diary()
	local entry = diary[key]
	if type(entry) ~= "table" then
		entry = {
			key = key,
			title = parsed_title,
			season = season,
			episode = episode,
			last_episode = episode,
			last_uri = uri,
			updated_at = now_unix(),
		}
		diary[key] = entry
	else
		entry.title = str_or(entry.title, parsed_title)
		entry.last_episode = episode
		entry.episode = math.max(math.floor(num_or(entry.episode, 0)), episode)
		if uri ~= "" then
			entry.last_uri = uri
		end
		entry.updated_at = now_unix()
	end

	save_diary(diary)

	try_auto_bind_entry(entry, season)
	save_diary(diary)

	if folder_key and tonumber(entry.shiki_id) then
		local fb = load_folder_bindings()
		if fb[folder_key] ~= key then
			fb[folder_key] = key
			save_folder_bindings(fb)
		end
	end

	local display_name = str_or(entry.shiki_name, str_or(entry.title, parsed_title))
	local total_ep = math.floor(num_or(entry.total_episodes, 0))
	local ep_str = if total_ep > 0
		then (tostring(entry.episode) .. "/" .. tostring(total_ep))
		else tostring(entry.episode)

	local synced_ep = math.floor(num_or(entry.synced_episode, 0))
	if has_any_auth() and tonumber(entry.shiki_id) and entry.episode > synced_ep then
		local ok, msg = push_entry_to_shiki(entry, nil, false)
		if not ok then
			entry.last_sync_error = msg
		end
		save_diary(diary)

		if notify then
			if ok then
				opvs.player.toast("Shikimori ✓ " .. display_name .. " — серия " .. ep_str)
			else
				opvs.player.toast("Дневник: " .. display_name .. " сер. " .. ep_str .. " (офлайн: " .. msg .. ")")
			end
		end
	elseif notify then
		local suffix = if tonumber(entry.shiki_id) then " (в дневнике)" else " (локально)"
		opvs.player.toast("Трекер: " .. display_name .. " — серия " .. ep_str .. suffix)
	end

	refresh_pill()
	refresh_watched()
end

local function unmark_episode_in_diary(key: string, ep: number, fallback_title: string, notify: boolean)
	local diary = load_diary()
	local entry = diary[key]
	if type(entry) ~= "table" and fallback_title ~= "" then
		local season_hint = tonumber(string.match(key, "#s(%d+)$"))
		local ul = find_user_list_match(fallback_title, season_hint)
		if ul then
			apply_user_list_match_to_diary(key, fallback_title, season_hint, ul)
			diary = load_diary()
			entry = diary[key]
		end
	end
	if type(entry) ~= "table" then
		if notify then
			opvs.player.toast("Отметка снята")
		end
		refresh_pill()
		refresh_watched()
		return
	end

	local cur_ep = math.floor(num_or(entry.episode, 0))
	if cur_ep >= ep then
		local prev_ep = math.max(0, ep - 1)
		entry.episode = prev_ep
		entry.last_episode = prev_ep
		entry.updated_at = now_unix()
		save_diary(diary)

		local shiki_id = math.floor(num_or(entry.shiki_id, 0))
		local disp = str_or(entry.shiki_name, str_or(entry.title, fallback_title))
		if shiki_id > 0 then
			local total_ep = math.floor(num_or(entry.total_episodes, 0))
			local next_status = if prev_ep == 0 then "planned" else "watching"
			upsert_user_list_cache(
				shiki_id,
				str_or(entry.shiki_orig_name, str_or(entry.title, "")),
				str_or(entry.shiki_name, ""),
				str_or(entry.shiki_url, ""),
				total_ep,
				prev_ep,
				next_status,
				tonumber(entry.rate_id)
			)
		end
		if has_any_auth() and shiki_id > 0 then
			local ok, msg = push_entry_to_shiki(entry, nil, true)
			if not ok then
				entry.last_sync_error = msg
			end
			save_diary(diary)
			if notify then
				if ok then
					opvs.player.toast("Shikimori: отметка снята (" .. disp .. " -> сер. " .. tostring(prev_ep) .. ")")
				else
					opvs.player.toast("Дневник: отметка снята (" .. disp .. " -> сер. " .. tostring(prev_ep) .. ")")
				end
			end
		elseif notify then
			opvs.player.toast("Дневник: отметка снята (" .. disp .. " -> сер. " .. tostring(prev_ep) .. ")")
		end
	end

	refresh_pill()
	refresh_watched()
end

-- ── Подписка на события плеера, веб-навигации и плейлиста (EventBus) ─────────

local function begin_session(uri: string, raw_title: string, duration: number, player_host_opt: string?)
	local clean_uri = trim(uri)
	if clean_uri == "" then
		current_session = nil
		refresh_pill()
		return
	end

	local web = is_web_uri(clean_uri)
	local parsed_title, season, episode = parse_media_info(clean_uri, raw_title)
	local fb = load_folder_bindings()
	local bound_key, folder_key = lookup_binding_key(clean_uri, fb)
	local key = if bound_key then bound_key else make_diary_key(parsed_title, season)

	-- Слой 1: мгновенный локальный матч с личным списком Shikimori (0 запросов в сеть)
	local ul_match = if not bound_key and parsed_title ~= ""
		then find_user_list_match(parsed_title, season)
		else nil

	local eff_player_host = trim(player_host_opt)
	if web then
		local norm = normalize_web_compare_url(clean_uri)
		if eff_player_host == "" and last_web_page and last_web_page.norm_url == norm then
			eff_player_host = last_web_page.player_host
		end
		last_web_page = {
			uri = clean_uri,
			norm_url = norm,
			title = if raw_title ~= "" then raw_title elseif last_web_page and last_web_page.norm_url == norm then last_web_page.title else "",
			player_host = eff_player_host,
			has_video = true,
			duration = if duration > 0 then duration elseif last_web_page and last_web_page.norm_url == norm then last_web_page.duration else 0,
		}
		if
			not is_web_session_allowed(
				clean_uri,
				raw_title,
				parsed_title,
				key,
				eff_player_host,
				bound_key ~= nil,
				ul_match ~= nil
			)
		then
			current_session = nil
			refresh_pill()
			return
		end
		if parsed_title == "" and bound_key then
			local entry = load_diary()[bound_key]
			if type(entry) == "table" then
				parsed_title = str_or(entry.shiki_name, str_or(entry.title, raw_title))
			end
		end
	else
		last_web_page = nil
	end

	if ul_match and key ~= "" then
		apply_user_list_match_to_diary(key, parsed_title, season, ul_match)
	end

	current_session = {
		uri = clean_uri,
		is_web = web,
		raw_title = raw_title,
		parsed_title = parsed_title,
		player_host = eff_player_host,
		folder_key = folder_key,
		key = key,
		season = season,
		episode = episode,
		duration = duration,
		marked = marked_uris[clean_uri] == true,
		unmarked = false,
	}
	refresh_pill()
end

opvs.events.on("media_changed", function(ev)
	if type(ev) ~= "table" or ev.is_audio == true then
		current_session = nil
		last_web_page = nil
		refresh_pill()
		return
	end
	local uri = str_or(ev.uri, "")
	local title = str_or(ev.title, "")
	local dur = num_or(ev.duration, 0)
	if uri == "" then
		current_session = nil
		last_web_page = nil
		refresh_pill()
		return
	end
	begin_session(uri, title, dur, "")
end)

opvs.events.on("web_url_changed", function(ev)
	if type(ev) ~= "table" then
		return
	end
	local url = str_or(ev.url, "")
	local title = str_or(ev.title, "")
	if url == "" then
		last_web_page = nil
		if current_session and current_session.is_web then
			current_session = nil
			refresh_pill()
		end
		return
	end

	local next_norm = normalize_web_compare_url(url)
	local same_page = last_web_page ~= nil and last_web_page.norm_url == next_norm
	local prev_has_video = if same_page and last_web_page then last_web_page.has_video else false
	local prev_player_host = if same_page and last_web_page then last_web_page.player_host else ""
	local prev_duration = if same_page and last_web_page then last_web_page.duration else 0
	local prev_title = if same_page and last_web_page then last_web_page.title else ""

	last_web_page = {
		uri = url,
		norm_url = next_norm,
		title = if title ~= "" then title else prev_title,
		player_host = prev_player_host,
		has_video = prev_has_video,
		duration = prev_duration,
	}

	if current_session and current_session.is_web then
		local cur_norm = normalize_web_compare_url(current_session.uri)
		if cur_norm ~= next_norm then
			-- Уход со страницы серии (в каталог, на главную и т.п.): сбрасываем пилюлю до нового <video>.
			current_session = nil
			refresh_pill()
		elseif title ~= "" and title ~= current_session.raw_title then
			local parsed_next = parse_media_info(url, title)
			if parsed_next ~= "" then
				begin_session(url, title, current_session.duration, current_session.player_host)
			end
		end
	elseif prev_has_video and title ~= "" and title ~= prev_title then
		-- SPA-случай (Netflix и др.): <video> уже запущен, а document.title подгрузился на секунду позже.
		begin_session(url, title, prev_duration, prev_player_host)
	end
end)

opvs.events.on("web_video_meta", function(ev)
	if type(ev) ~= "table" then
		return
	end
	local url = str_or(ev.url, "")
	local p_host = string.lower(str_or(ev.player_host, ""))
	if url == "" or p_host == "" then
		return
	end
	local norm = normalize_web_compare_url(url)
	local title = str_or(ev.title, "")
	local dur = num_or(ev.duration, 0)

	local prev_title = if last_web_page and last_web_page.norm_url == norm then last_web_page.title else ""
	last_web_page = {
		uri = url,
		norm_url = norm,
		title = if title ~= "" then title else prev_title,
		player_host = p_host,
		has_video = true,
		duration = dur,
	}

	if current_session and current_session.is_web and normalize_web_compare_url(current_session.uri) == norm then
		current_session.player_host = p_host
	elseif is_anime_player_host(p_host) then
		begin_session(url, if title ~= "" then title else prev_title, dur, p_host)
	end
end)

opvs.events.on("playback_progress", function(ev)
	if type(ev) ~= "table" or ev.is_audio == true then
		return
	end
	local uri = str_or(ev.uri, "")
	if uri == "" then
		return
	end
	local raw_title = str_or(ev.title, "")
	local pos = num_or(ev.position, 0)
	local dur = num_or(ev.duration, 0)

	local p_host = ""
	if is_web_uri(uri) and last_web_page and last_web_page.norm_url == normalize_web_compare_url(uri) then
		p_host = last_web_page.player_host
	end

	local need_new_session = not current_session
		or current_session.uri ~= uri
		or (current_session.is_web and raw_title ~= "" and current_session.raw_title ~= raw_title)
	if need_new_session then
		begin_session(uri, raw_title, dur, p_host)
	end
	if not current_session then
		return
	end
	current_session.duration = dur

	if current_session.marked or current_session.unmarked then
		return
	end
	if dur < MIN_TRACK_DURATION_SEC or pos <= 0 then
		return
	end
	if (pos / dur) < get_watch_threshold() then
		return
	end

	if not current_session.episode or current_session.parsed_title == "" then
		return
	end

	current_session.marked = true
	marked_uris[uri] = true
	record_episode_watched(
		current_session.parsed_title,
		current_session.season,
		current_session.episode,
		uri,
		true,
		current_session.key,
		current_session.folder_key
	)
end)

opvs.events.on("playlist_updated", function(ev)
	if type(ev) ~= "table" or type(ev.uris) ~= "table" then
		last_playlist_uris = {}
	else
		local next_list = {}
		for _, u in ipairs(ev.uris) do
			if type(u) == "string" and trim(u) ~= "" then
				table.insert(next_list, trim(u))
			end
		end
		last_playlist_uris = next_list
	end
	refresh_watched()
end)

-- ── Фоновые команды плагина (opvs.commands) ──────────────────────────────────

opvs.commands.register("oauth_login", function()
	local client_id, client_secret = get_oauth_client_creds()
	if not client_id then
		opvs.player.toast("Сначала впиши OAuth Client ID в настройках плагина")
		return
	end

	local state = opvs.crypto.random_b64url(16)
	local params = {
		{ "client_id", client_id },
		{ "redirect_uri", OAUTH_REDIRECT_URI },
		{ "response_type", "code" },
		{ "scope", "user_rates" },
		{ "state", state },
	}

	if not client_secret then
		local verifier = opvs.crypto.random_b64url(48)
		local challenge = opvs.crypto.sha256_b64url(verifier)
		pending_pkce_verifier = verifier
		pcall(function()
			opvs.storage.set("oauth_pkce_verifier", verifier)
		end)
		table.insert(params, { "code_challenge", challenge })
		table.insert(params, { "code_challenge_method", "S256" })
	else
		pending_pkce_verifier = nil
		pcall(function()
			opvs.storage.remove("oauth_pkce_verifier")
		end)
	end

	local auth_url = get_api_base() .. "/oauth/authorize?" .. form_encode(params)
	opvs.player.open_web(auth_url)
	opvs.player.toast("Нажми «Разрешить» в WebView и вставь выданный код в поле «Код авторизации»")
end)

opvs.commands.register("on_oauth_code", function(raw_code)
	local code = trim(raw_code)
	pcall(function()
		opvs.storage.remove("oauth_code")
	end)
	if code == "" then
		return
	end

	local client_id, client_secret = get_oauth_client_creds()
	if not client_id then
		opvs.player.toast("Shikimori: не указан OAuth Client ID")
		return
	end

	opvs.tasks.update({
		id = "shiki-auth",
		title = "Shikimori OAuth",
		detail = "Обмен кода на токен...",
		progress = -1,
		status = "running",
		can_cancel = false,
	})

	local fields = {
		{ "grant_type", "authorization_code" },
		{ "client_id", client_id },
		{ "code", code },
		{ "redirect_uri", OAUTH_REDIRECT_URI },
	}
	if client_secret then
		table.insert(fields, { "client_secret", client_secret })
	else
		local verifier = pending_pkce_verifier or str_or(opvs.storage.get("oauth_pkce_verifier"), "")
		if verifier == "" then
			opvs.tasks.update({
				id = "shiki-auth",
				title = "Shikimori OAuth",
				detail = "Нет PKCE verifier — нажми «Войти в Shikimori» ещё раз",
				progress = 0,
				status = "error",
				can_cancel = false,
			})
			opvs.player.toast("Shikimori: нажми «Войти в Shikimori» заново для PKCE")
			return
		end
		table.insert(fields, { "code_verifier", verifier })
	end

	local data, err = oauth_token_post(fields)
	pending_pkce_verifier = nil
	pcall(function()
		opvs.storage.remove("oauth_pkce_verifier")
	end)

	if not data or not save_oauth_token_pair(data) then
		opvs.tasks.update({
			id = "shiki-auth",
			title = "Shikimori OAuth",
			detail = err or "Код отклонён сервером",
			progress = 0,
			status = "error",
			can_cancel = false,
		})
		opvs.player.toast("Shikimori OAuth: " .. (err or "код отклонён"))
		return
	end

	pcall(function()
		opvs.storage.remove("user_id")
		opvs.storage.remove("user_nickname")
	end)

	local uid, who_err = ensure_user_id()
	if not uid then
		opvs.tasks.update({
			id = "shiki-auth",
			title = "Shikimori OAuth",
			detail = who_err or "Токен сохранён, но профиль не проверен",
			progress = 1,
			status = "error",
			can_cancel = false,
		})
		opvs.player.toast("Shikimori: " .. (who_err or "ошибка проверки профиля"))
		refresh_pill()
		return
	end

	local pulled = pull_user_list_from_shiki()
	local _, _, nick = get_auth()
	local label = "@" .. (nick or tostring(uid))
	local detail = if pulled > 0
		then ("Подключён " .. label .. " • загружено тайтлов: " .. tostring(pulled))
		else ("Подключён " .. label .. " (автообновление токена активно)")
	opvs.tasks.update({
		id = "shiki-auth",
		title = "Shikimori",
		detail = detail,
		progress = 1,
		status = "done",
		can_cancel = false,
	})
	opvs.player.toast("Shikimori подключён: " .. label)
	refresh_pill()
	refresh_watched()
end)

opvs.commands.register("set_token", function(raw_token)
	local token = trim(raw_token)
	if #token < 10 then
		opvs.player.toast("Shikimori: слишком короткий OAuth-токен")
		return
	end
	pcall(function()
		opvs.storage.set("oauth_token", token)
		opvs.storage.remove("user_id")
		opvs.storage.remove("user_nickname")
	end)
	local uid, err = ensure_user_id()
	if not uid then
		clear_auth_tokens()
		opvs.player.toast("Shikimori: " .. (err or "токен не принят"))
		return
	end
	pull_user_list_from_shiki()
	local _, _, nick = get_auth()
	opvs.player.toast("Shikimori подключён: @" .. (nick or tostring(uid)))
	refresh_pill()
	refresh_watched()
end)

opvs.commands.register("on_network_changed", function()
	active_mirror_override = nil
	search_cache = {}
	auto_match_tried = {}
	local base = get_primary_api_base()
	opvs.log.info("Shikimori сеть обновлена: primary=" .. base)
	opvs.player.toast("Shikimori домен: " .. base)
end)

opvs.commands.register("test_connection", function()
	local bases = get_candidate_bases()
	if #bases == 0 then
		opvs.player.toast("Shikimori: не указан ни один домен")
		return
	end

	opvs.tasks.update({
		id = "shiki-test",
		title = "Shikimori",
		detail = "Проверка зеркал...",
		progress = -1,
		status = "running",
		can_cancel = false,
	})

	local working_base: string? = nil
	local last_err = "нет ответа"
	for idx, base_url in ipairs(bases) do
		opvs.tasks.update({
			id = "shiki-test",
			title = "Shikimori",
			detail = "Проверка " .. base_url .. " (" .. tostring(idx) .. "/" .. tostring(#bases) .. ")",
			progress = (idx - 1) / #bases,
			status = "running",
			can_cancel = false,
		})
		local data, err = shiki_request_single(base_url, "GET", "/api/animes?limit=1", nil, false)
		if data ~= nil then
			working_base = base_url
			break
		end
		last_err = err or last_err
	end

	if not working_base then
		opvs.tasks.update({
			id = "shiki-test",
			title = "Shikimori",
			detail = last_err,
			progress = 0,
			status = "error",
			can_cancel = false,
		})
		opvs.player.toast("Shikimori недоступен: " .. last_err)
		return
	end

	active_mirror_override = working_base
	local summary = "OK: " .. working_base
	if has_any_auth() then
		pcall(function()
			opvs.storage.remove("user_id")
		end)
		local uid, auth_err = ensure_user_id()
		if uid then
			local pulled = pull_user_list_from_shiki()
			local _, _, nick = get_auth()
			summary = summary .. " • @" .. (nick or tostring(uid))
			if pulled > 0 then
				summary = summary .. " (" .. tostring(pulled) .. " в списке)"
			end
		else
			summary = summary .. " • OAuth: " .. (auth_err or "ошибка")
		end
	end

	opvs.tasks.update({
		id = "shiki-test",
		title = "Shikimori",
		detail = summary,
		progress = 1,
		status = "done",
		can_cancel = false,
	})
	opvs.player.toast("Shikimori — " .. summary)
	refresh_pill()
	refresh_watched()
end)

opvs.commands.register("open_oauth", function()
	opvs.player.open_web(get_api_base() .. "/oauth/applications")
end)

opvs.commands.register("logout", function()
	clear_auth_tokens()
	opvs.player.toast("Shikimori: выполнен выход, дневник работает локально")
	refresh_pill()
end)

opvs.commands.register("set_mirror", function(raw_url)
	local base = normalize_base_url(raw_url)
	if not base then
		opvs.player.toast("Укажите адрес вида https://shikimori.io")
		return
	end
	pcall(function()
		opvs.storage.set("api_base", base)
	end)
	active_mirror_override = nil
	search_cache = {}
	auto_match_tried = {}
	opvs.player.toast("Shikimori домен: " .. base)
end)

opvs.commands.register("ignore_current_host", function()
	local uri = if current_session and current_session.is_web
		then current_session.uri
		elseif last_web_page then last_web_page.uri
		else ""
	local host = extract_url_host(uri)
	if host == "" then
		return
	end
	local ignored = load_ignored_hosts()
	ignored[host] = true
	save_ignored_hosts(ignored)
	if current_session and current_session.is_web then
		current_session = nil
	end
	refresh_pill()
	opvs.player.toast("Shikimori скрыт на " .. host .. " (вернуть можно через Омнибокс sh:)")
end)

opvs.commands.register("unignore_host", function(raw_host)
	local host = string.lower(trim(raw_host))
	if host == "" then
		return
	end
	local ignored = load_ignored_hosts()
	ignored[host] = nil
	save_ignored_hosts(ignored)
	opvs.player.toast("Shikimori снова активен на " .. host)
	if last_web_page and last_web_page.has_video and extract_url_host(last_web_page.uri) == host then
		begin_session(last_web_page.uri, last_web_page.title, last_web_page.duration, last_web_page.player_host)
	end
end)

opvs.commands.register("mark_current", function()
	if not current_session or current_session.parsed_title == "" then
		opvs.player.toast("Сейчас нет активного видео для отметки")
		return
	end
	local ep = current_session.episode or 1
	current_session.marked = true
	current_session.unmarked = false
	marked_uris[current_session.uri] = true
	record_episode_watched(
		current_session.parsed_title,
		current_session.season,
		ep,
		current_session.uri,
		true,
		current_session.key,
		current_session.folder_key
	)
end)

opvs.commands.register("increment_current", function()
	if not current_session or current_session.parsed_title == "" then
		opvs.player.toast("Сейчас нет активного видео для отметки")
		return
	end
	local diary = load_diary()
	local entry = diary[current_session.key]
	local tracked_ep = if type(entry) == "table" then math.floor(num_or(entry.episode, 0)) else 0
	local next_ep = tracked_ep + 1
	current_session.marked = true
	current_session.unmarked = false
	record_episode_watched(
		current_session.parsed_title,
		current_session.season,
		next_ep,
		current_session.uri,
		true,
		current_session.key,
		current_session.folder_key
	)
end)

opvs.commands.register("unmark_current", function()
	if not current_session or current_session.parsed_title == "" then
		return
	end
	local ep = current_session.episode
	if not ep then
		local diary = load_diary()
		local entry = diary[current_session.key]
		ep = if type(entry) == "table" then math.floor(num_or(entry.episode, 1)) else 1
	end
	current_session.marked = false
	current_session.unmarked = true
	marked_uris[current_session.uri] = nil
	unmark_episode_in_diary(current_session.key, ep, current_session.parsed_title, true)
end)

opvs.commands.register("toggle_uri", function(raw_uri)
	local uri = trim(raw_uri)
	if uri == "" then
		return
	end
	local diary = load_diary()
	local fb = load_folder_bindings()
	local key, title, season, ep, folder_key = resolve_uri_meta(uri, fb)
	if title == "" then
		return
	end
	local eff_ep = ep or 1
	local already_watched = is_uri_watched_in_diary(uri, diary, fb)

	if already_watched then
		marked_uris[uri] = nil
		if current_session and current_session.uri == uri then
			current_session.marked = false
			current_session.unmarked = true
		end
		unmark_episode_in_diary(key, eff_ep, title, true)
	else
		marked_uris[uri] = true
		if current_session and current_session.uri == uri then
			current_session.marked = true
			current_session.unmarked = false
		end
		record_episode_watched(title, season, eff_ep, uri, true, key, folder_key)
	end
end)

opvs.commands.register("open_bind_dialog", function()
	local q = ""
	if current_session and current_session.parsed_title ~= "" then
		q = current_session.parsed_title
	elseif last_web_page and last_web_page.uri ~= "" then
		q = parse_media_info(last_web_page.uri, last_web_page.title)
	end
	if q ~= "" then
		opvs.player.open_omnibox("sh: bind: " .. q)
	else
		opvs.player.open_omnibox("sh: bind: ")
	end
end)

opvs.commands.register("open_current_shiki", function()
	if current_session then
		local diary = load_diary()
		local entry = diary[current_session.key]
		if type(entry) == "table" and str_or(entry.shiki_url, "") ~= "" then
			opvs.player.open_web(str_or(entry.shiki_url, get_api_base()))
			return
		end
	end
	opvs.player.open_web(get_api_base())
end)

opvs.commands.register("set_episode", function(raw_arg)
	local ok_dec, payload = pcall(function()
		return opvs.json.decode(raw_arg)
	end)
	if not ok_dec or type(payload) ~= "table" then
		return
	end
	local key = str_or(payload.key, "")
	local ep = math.floor(num_or(payload.episode, 0))
	if key == "" or ep < 1 then
		return
	end

	local diary = load_diary()
	local entry = diary[key]
	if type(entry) ~= "table" then
		entry = {
			key = key,
			title = str_or(payload.title, key),
			episode = ep,
			last_episode = ep,
			last_uri = str_or(payload.uri, ""),
			updated_at = now_unix(),
		}
		diary[key] = entry
	else
		entry.episode = ep
		entry.last_episode = ep
		entry.updated_at = now_unix()
	end
	save_diary(diary)

	local display = str_or(entry.shiki_name, str_or(entry.title, key))
	if has_any_auth() and tonumber(entry.shiki_id) then
		local ok, msg = push_entry_to_shiki(entry, nil, true)
		if not ok then
			entry.last_sync_error = msg
		end
		save_diary(diary)
		if ok then
			opvs.player.toast("Shikimori ✓ " .. display .. " — серия " .. tostring(ep))
		else
			opvs.player.toast("Дневник: " .. display .. " — сер. " .. tostring(ep) .. " (" .. msg .. ")")
		end
	else
		opvs.player.toast("Дневник: " .. display .. " — серия " .. tostring(ep))
	end
	refresh_pill()
	refresh_watched()
end)

opvs.commands.register("bind_anime", function(raw_arg)
	local ok_dec, payload = pcall(function()
		return opvs.json.decode(raw_arg)
	end)
	if not ok_dec or type(payload) ~= "table" then
		return
	end

	local shiki_id = math.floor(num_or(payload.shiki_id, 0))
	if shiki_id <= 0 then
		return
	end
	local shiki_name = str_or(payload.display, "Anime #" .. tostring(shiki_id))
	local orig_name = str_or(payload.name, shiki_name)
	local shiki_url = str_or(payload.url, full_shiki_url("/animes/" .. tostring(shiki_id)))
	local total_ep = math.floor(num_or(payload.episodes, 0))

	local diary = load_diary()
	local target_key = str_or(payload.key, "")
	if target_key == "" and current_session and current_session.key ~= "" then
		target_key = current_session.key
	end
	if target_key == "" and last_web_page and last_web_page.uri ~= "" then
		local parsed_w, sn_w = parse_media_info(last_web_page.uri, last_web_page.title)
		target_key = make_diary_key(if parsed_w ~= "" then parsed_w else shiki_name, sn_w)
	end
	if target_key == "" then
		local sorted = sorted_diary_entries(diary)
		if #sorted > 0 then
			target_key = sorted[1].key
		end
	end
	if target_key == "" then
		target_key = make_diary_key(shiki_name, nil)
	end

	-- Подтягиваем прогресс из кэша списка Shikimori, чтобы не обнулить ранее просмотренные серии
	local ul_prev = load_user_list()[tostring(shiki_id)]
	local ul_watched = if type(ul_prev) == "table" then math.floor(num_or(ul_prev.watched, 0)) else 0
	local ul_rate_id = if type(ul_prev) == "table" then tonumber(ul_prev.rate_id) else nil

	local entry = diary[target_key]
	if type(entry) ~= "table" then
		local init_ep = ul_watched
		if current_session and current_session.marked and current_session.episode then
			init_ep = math.max(init_ep, current_session.episode)
		end
		entry = {
			key = target_key,
			title = if current_session and current_session.parsed_title ~= ""
				then current_session.parsed_title
				else shiki_name,
			episode = init_ep,
			last_episode = init_ep,
			last_uri = if current_session
				then current_session.uri
				elseif last_web_page then last_web_page.uri
				else "",
			updated_at = now_unix(),
		}
		diary[target_key] = entry
	elseif ul_watched > math.floor(num_or(entry.episode, 0)) then
		entry.episode = ul_watched
	end

	entry.shiki_id = shiki_id
	entry.shiki_name = shiki_name
	entry.shiki_url = shiki_url
	entry.total_episodes = total_ep
	entry.rate_id = ul_rate_id
	entry.synced_episode = if ul_watched > 0 then ul_watched else 0
	entry.updated_at = now_unix()
	save_diary(diary)

	-- Сразу кладём тайтл в кэш Слоя 1, чтобы дальше он узнавался везде автоматически
	upsert_user_list_cache(
		shiki_id,
		orig_name,
		shiki_name,
		shiki_url,
		total_ep,
		math.floor(num_or(entry.episode, 0)),
		"watching",
		ul_rate_id
	)

	local container_bound = false
	local is_web_bind = false
	if current_session and current_session.folder_key then
		local fb = load_folder_bindings()
		fb[current_session.folder_key] = target_key
		save_folder_bindings(fb)
		current_session.key = target_key
		container_bound = true
		is_web_bind = current_session.is_web
	elseif last_web_page and last_web_page.uri ~= "" then
		local slot = extract_folder_key(last_web_page.uri)
		if slot then
			local fb = load_folder_bindings()
			fb[slot] = target_key
			save_folder_bindings(fb)
			container_bound = true
			is_web_bind = true
			begin_session(
				last_web_page.uri,
				last_web_page.title,
				last_web_page.duration,
				last_web_page.player_host
			)
		end
	end

	-- Если авторизованы — сразу добавляем тайтл в «Смотрю» на Shikimori в фоне (без перехода на сайт)
	if has_any_auth() then
		local ok, msg = push_entry_to_shiki(entry, "watching", false)
		if not ok then
			entry.last_sync_error = msg
		end
		save_diary(diary)
		local ep_after = math.floor(num_or(entry.episode, 0))
		if ok then
			if ep_after > 0 then
				opvs.player.toast("Shikimori ✓ «Смотрю»: " .. shiki_name .. " (сер. " .. tostring(ep_after) .. ")")
			else
				opvs.player.toast("Добавлено в «Смотрю» на Shikimori: " .. shiki_name)
			end
			refresh_pill()
			refresh_watched()
			return
		end
	end

	if container_bound then
		if is_web_bind then
			opvs.player.toast("Страница привязана: " .. shiki_name)
		else
			opvs.player.toast("Папка привязана: " .. shiki_name)
		end
	else
		opvs.player.toast("Добавлено в дневник: " .. shiki_name)
	end
	refresh_pill()
	refresh_watched()
end)

opvs.commands.register("sync_all", function()
	if not has_any_auth() then
		opvs.player.toast("Войди в Shikimori в Настройках -> Плагины -> Shikimori Трекер")
		return
	end

	local diary = load_diary()
	local pending = {}
	for _, entry in ipairs(sorted_diary_entries(diary)) do
		local ep = math.floor(num_or(entry.episode, 0))
		local synced = math.floor(num_or(entry.synced_episode, 0))
		if tonumber(entry.shiki_id) and ep ~= synced then
			table.insert(pending, entry)
		end
	end

	local synced_cnt = 0
	local err_cnt = 0
	for idx, entry in ipairs(pending) do
		if opvs.tasks.is_cancelled() then
			break
		end
		local name = str_or(entry.shiki_name, str_or(entry.title, "?"))
		opvs.tasks.update({
			id = "shiki-sync",
			title = "Синхронизация Shikimori",
			detail = name .. " (" .. tostring(idx) .. "/" .. tostring(#pending) .. ")",
			progress = (idx - 1) / math.max(1, #pending),
			status = "running",
			can_cancel = true,
		})

		local ok, msg = push_entry_to_shiki(entry, nil, false)
		if ok then
			synced_cnt += 1
		else
			err_cnt += 1
			entry.last_sync_error = msg
		end
		save_diary(diary)
	end

	if opvs.tasks.is_cancelled() then
		opvs.tasks.update({
			id = "shiki-sync",
			title = "Синхронизация Shikimori",
			detail = "Отменено (" .. tostring(synced_cnt) .. "/" .. tostring(#pending) .. ")",
			progress = 0,
			status = "cancelled",
			can_cancel = false,
		})
		return
	end

	opvs.tasks.update({
		id = "shiki-sync",
		title = "Синхронизация Shikimori",
		detail = "Обновление локального списка «Смотрю / Запланировано»...",
		progress = -1,
		status = "running",
		can_cancel = false,
	})
	local pulled, pull_err = pull_user_list_from_shiki()

	local parts = {}
	if #pending > 0 then
		table.insert(parts, "отправлено: " .. tostring(synced_cnt))
	end
	if err_cnt > 0 then
		table.insert(parts, "ошибок: " .. tostring(err_cnt))
	end
	if pulled > 0 then
		table.insert(parts, "в списке: " .. tostring(pulled))
	elseif pull_err and #pending == 0 then
		table.insert(parts, pull_err)
	end
	local summary = if #parts > 0 then table.concat(parts, " • ") else "дневник актуален"

	opvs.tasks.update({
		id = "shiki-sync",
		title = "Shikimori",
		detail = summary,
		progress = 1,
		status = if err_cnt > 0 and synced_cnt == 0 then "error" else "done",
		can_cancel = false,
	})
	opvs.player.toast("Shikimori: " .. summary)
	refresh_pill()
	refresh_watched()
end)

opvs.commands.register("clear_diary", function()
	save_diary({})
	save_folder_bindings({})
	save_ignored_hosts({})
	marked_uris = {}
	auto_match_tried = {}
	if current_session then
		current_session.marked = false
		current_session.unmarked = false
	end
	opvs.player.toast("Локальный дневник Shikimori очищен")
	refresh_pill()
	refresh_watched()
end)

-- ── Формирование карточек Омнибокса ──────────────────────────────────────────

local function diary_entry_to_item(entry: any, score: number): any
	local display = str_or(entry.shiki_name, str_or(entry.title, "Без названия"))
	local ep = math.floor(num_or(entry.episode, 0))
	local total = math.floor(num_or(entry.total_episodes, 0))
	local synced = math.floor(num_or(entry.synced_episode, 0))
	local ep_label = if total > 0 then (tostring(ep) .. "/" .. tostring(total)) else tostring(ep)

	local parts = {}
	if tonumber(entry.shiki_id) then
		if synced == ep and ep > 0 then
			table.insert(parts, "Shikimori ✓")
		elseif has_any_auth() then
			table.insert(parts, "ожидает sync")
		else
			table.insert(parts, "Shikimori #" .. tostring(entry.shiki_id))
		end
	else
		table.insert(parts, "локально • привязать: bind: " .. str_or(entry.title, display))
	end

	local shiki_url = str_or(entry.shiki_url, "")
	local last_uri = str_or(entry.last_uri, "")

	local item: any = {
		id = "diary:" .. str_or(entry.key, display),
		title = display .. " — сер. " .. ep_label,
		subtitle = table.concat(parts, " • "),
		badge = if synced == ep and ep > 0 then "SYNC" else ("EP " .. tostring(ep)),
		kind = if shiki_url ~= "" then "web_page" else "video",
		score = score,
	}
	if shiki_url ~= "" then
		item.url = shiki_url
	elseif last_uri ~= "" then
		item.uri = last_uri
	else
		item.command = "sync_all"
		item.arg = ""
	end
	return item
end

local function build_home_feed(limit: number): { any }
	local items = {}
	local diary = load_diary()
	local entries = sorted_diary_entries(diary)

	-- Вариант 2: если открыта веб-страница или локальное видео, ещё не привязанное к Shikimori —
	-- самая первая карточка позволяет добавить тайтл в «Смотрю» в 2 клика без набора текста.
	local active_bound = false
	if current_session and current_session.key ~= "" then
		local cur_e = diary[current_session.key]
		active_bound = type(cur_e) == "table" and tonumber(cur_e.shiki_id) ~= nil
	end

	if not active_bound then
		local cand_title = ""
		if current_session and current_session.parsed_title ~= "" then
			cand_title = current_session.parsed_title
		elseif last_web_page and last_web_page.uri ~= "" then
			local pt = parse_media_info(last_web_page.uri, last_web_page.title)
			cand_title = if pt ~= "" then pt else str_or(last_web_page.title, extract_url_host(last_web_page.uri))
		end
		if cand_title ~= "" then
			table.insert(items, {
				id = "shiki:add-current",
				title = "Добавить в «Смотрю» на Shikimori: " .. cand_title,
				subtitle = "Найти тайтл и привязать текущее видео в фоне (без перехода на сайт)",
				badge = "ADD",
				kind = "video",
				command = "open_bind_dialog",
				arg = "",
				score = 90000,
			})
		end
	end

	-- Если текущий сайт был скрыт кнопкой «Скрыть трекер», даём 1-клик возврат
	if last_web_page and last_web_page.uri ~= "" then
		local cur_host = extract_url_host(last_web_page.uri)
		if cur_host ~= "" and is_host_ignored(cur_host) then
			table.insert(items, {
				id = "shiki:unignore",
				title = "Вернуть трекер Shikimori на " .. cur_host,
				subtitle = "Сейчас этот домен находится в списке скрытых",
				badge = "HOST",
				kind = "web_page",
				command = "unignore_host",
				arg = cur_host,
				score = 85000,
			})
		end
	end

	if current_session and current_session.parsed_title ~= "" then
		local ep_txt = if current_session.episode
			then ("серия " .. tostring(current_session.episode))
			else "серия не определена (отметить +1)"
		local mark_label = if current_session.marked
			then ("Отмечено: " .. current_session.parsed_title .. " • " .. ep_txt)
			else ("Отметить сейчас: " .. current_session.parsed_title .. " • " .. ep_txt)
		table.insert(items, {
			id = "shiki:current",
			title = mark_label,
			subtitle = "Текущее видео • отметка серии в дневнике и на Shikimori",
			badge = if current_session.marked then "OK" else "NOW",
			kind = "video",
			command = if current_session.episode then "mark_current" else "increment_current",
			arg = "",
			score = 80000,
		})
	end

	local _, _, nick = get_auth()
	local unsynced = 0
	for _, entry in ipairs(entries) do
		local ep = math.floor(num_or(entry.episode, 0))
		local synced = math.floor(num_or(entry.synced_episode, 0))
		if tonumber(entry.shiki_id) and ep ~= synced then
			unsynced += 1
		end
	end

	local ul_count = 0
	for _ in pairs(load_user_list()) do
		ul_count += 1
	end

	local thr_pct = math.floor(get_watch_threshold() * 100 + 0.5)
	if has_any_auth() then
		local status_sub = if unsynced > 0
			then ("Ожидают отправки: " .. tostring(unsynced) .. " • клик для sync")
			else (
				"Автотрекинг на "
				.. tostring(thr_pct)
				.. "% • кэш списка: "
				.. tostring(ul_count)
				.. " • клик для sync"
			)
		table.insert(items, {
			id = "shiki:auth-ok",
			title = "Shikimori: @" .. (nick or "подключён"),
			subtitle = status_sub,
			badge = if unsynced > 0 then ("SYNC " .. tostring(unsynced)) else "SYNC",
			kind = "web_page",
			command = "sync_all",
			arg = "",
			score = 70000,
		})
	else
		table.insert(items, {
			id = "shiki:auth-hint",
			title = "Дневник локальный (" .. tostring(#entries) .. ") • " .. get_api_base(),
			subtitle = "Войди через OAuth2 в Настройках -> Плагины -> Shikimori",
			badge = "LOCAL",
			kind = "web_page",
			url = get_api_base() .. "/oauth/applications",
			score = 70000,
		})
	end

	local max_rows = math.min(MAX_DIARY_DISPLAY, math.max(4, limit - #items))
	for idx = 1, math.min(#entries, max_rows) do
		table.insert(items, diary_entry_to_item(entries[idx], 50000 - idx * 100))
	end

	return items
end

local function anime_subtitle(anime: any, tracked_ep: number?): string
	local parts = {}
	if anime.name ~= "" and anime.russian ~= "" and anime.name ~= anime.russian then
		table.insert(parts, anime.name)
	end
	if anime.score ~= "" and anime.score ~= "0.0" then
		table.insert(parts, "★ " .. anime.score)
	end
	if anime.episodes > 0 then
		table.insert(parts, tostring(anime.episodes) .. " эп.")
	elseif anime.episodes_aired > 0 then
		table.insert(parts, tostring(anime.episodes_aired) .. "/? эп.")
	end
	local year = string.match(anime.aired_on, "^(%d%d%d%d)")
	if year then
		table.insert(parts, year)
	end
	if tracked_ep and tracked_ep > 0 then
		table.insert(parts, "в дневнике: сер. " .. tostring(tracked_ep))
	end
	return table.concat(parts, " • ")
end

local function build_bind_results(bind_query: string, limit: number): { any }
	local q = trim(bind_query)
	local target_key = ""
	local target_title = ""

	if current_session and current_session.parsed_title ~= "" then
		target_key = current_session.key
		target_title = current_session.parsed_title
	elseif last_web_page and last_web_page.uri ~= "" then
		local parsed_w = parse_media_info(last_web_page.uri, last_web_page.title)
		target_title = parsed_w
	else
		local sorted = sorted_diary_entries(load_diary())
		if #sorted > 0 then
			target_key = sorted[1].key
			target_title = str_or(sorted[1].title, "")
		end
	end

	if q == "" then
		q = target_title
	end
	if #q < 2 then
		return {
			{
				id = "bind:hint",
				title = "Введи название тайтла (например, Spy x Family)",
				subtitle = "Добавит в «Смотрю» и привяжет текущее видео без перехода на сайт",
				badge = "BIND",
				kind = "web_page",
				url = get_api_base(),
				score = 50000,
			},
		}
	end

	local results, err = search_shiki_animes(q, math.min(limit, 12))
	if not results then
		return {
			{
				id = "bind:err",
				title = "Не удалось найти на Shikimori",
				subtitle = err or "ошибка сети",
				badge = "ERR",
				kind = "web_page",
				url = get_api_base(),
				score = 50000,
			},
		}
	end

	local prefix_lbl = if has_any_auth() then "В «Смотрю» -> " else "Привязать -> "
	local items = {}
	for idx, anime in ipairs(results) do
		table.insert(items, {
			id = "bind:" .. tostring(anime.id),
			title = prefix_lbl .. anime.display,
			subtitle = anime_subtitle(anime, nil),
			badge = anime.kind,
			kind = "web_page",
			command = "bind_anime",
			arg = opvs.json.encode({
				key = target_key,
				shiki_id = anime.id,
				name = anime.name,
				display = anime.display,
				url = anime.url,
				episodes = anime.episodes,
			}),
			score = 60000 - idx * 50,
		})
	end
	return items
end

-- ── Регистрация провайдера Омнибокса (explicit_only = true) ──────────────────

opvs.providers.register({
	name_ru = "Шикимори",
	name_en = "Shikimori",
	prefix = "sh:",
	icon_id = "film",
	placeholder_ru = "Поиск аниме, bind: <название>, mirror: <URL>, sync",
	placeholder_en = "Search anime, bind: <title>, mirror: <URL>, sync",
	explicit_only = true,
	priority = 70,
	home_feed = function(limit)
		return build_home_feed(limit)
	end,
	search = function(raw_query, limit)
		local q = trim(raw_query)
		if q == "" then
			return build_home_feed(limit)
		end

		local low = utf8_lower(q)

		local tok_val = string.match(q, "^[Tt][Oo][Kk][Ee][Nn]%s*:?%s+(.+)$")
			or string.match(q, "^[Tt][Oo][Kk][Ee][Nn]:(.+)$")
		if tok_val and trim(tok_val) ~= "" then
			return {
				{
					id = "cmd:set_token",
					title = "Сохранить и проверить OAuth-токен Shikimori",
					subtitle = "Клик проверит токен через /api/users/whoami",
					badge = "AUTH",
					kind = "web_page",
					command = "set_token",
					arg = trim(tok_val),
					score = 80000,
				},
			}
		end

		local mirror_val = string.match(q, "^[Mm][Ii][Rr][Rr][Oo][Rr]%s*:?%s+(.+)$")
			or string.match(q, "^[Mm][Ii][Rr][Rr][Oo][Rr]:(.+)$")
		if mirror_val and trim(mirror_val) ~= "" then
			return {
				{
					id = "cmd:set_mirror",
					title = "Сменить домен Shikimori -> " .. trim(mirror_val),
					subtitle = "Текущий: " .. get_api_base(),
					badge = "HOST",
					kind = "web_page",
					command = "set_mirror",
					arg = trim(mirror_val),
					score = 80000,
				},
			}
		end

		if low == "logout" or low == "выход" then
			return {
				{
					id = "cmd:logout",
					title = "Отключить аккаунт Shikimori (удалить токены)",
					subtitle = "Локальный дневник серий сохранится",
					badge = "AUTH",
					kind = "web_page",
					command = "logout",
					arg = "",
					score = 80000,
				},
			}
		end

		if low == "sync" or low == "синхр" then
			return {
				{
					id = "cmd:sync_all",
					title = "Синхронизировать дневник и список с Shikimori сейчас",
					subtitle = "Отправит прогресс и обновит кэш «Смотрю / Запланировано»",
					badge = "SYNC",
					kind = "web_page",
					command = "sync_all",
					arg = "",
					score = 80000,
				},
			}
		end

		if low == "test" or low == "тест" then
			return {
				{
					id = "cmd:test",
					title = "Проверить связь и зеркала Shikimori",
					subtitle = "Проверит " .. table.concat(get_candidate_bases(), ", "),
					badge = "NET",
					kind = "web_page",
					command = "test_connection",
					arg = "",
					score = 80000,
				},
			}
		end

		if low == "clear" or low == "очистить" then
			return {
				{
					id = "cmd:clear_diary",
					title = "Очистить локальный дневник Shikimori",
					subtitle = "Удалит локальные записи и привязки папок (сайт не трогает)",
					badge = "CLEAR",
					kind = "video",
					command = "clear_diary",
					arg = "",
					score = 80000,
				},
			}
		end

		local bind_q = string.match(q, "^[Bb][Ii][Nn][Dd]%s*:%s*(.*)$")
			or string.match(q, "^[Bb][Ii][Nn][Dd]%s+(.+)$")
			or string.match(low, "^привязать%s*:?%s*(.*)$")
		if bind_q ~= nil or low == "bind" then
			return build_bind_results(bind_q or "", limit)
		end

		local manual_ep_str = string.match(low, "^ep%s*:?%s*(%d+)$")
		if low == "+1" or manual_ep_str then
			local diary = load_diary()
			local sorted = sorted_diary_entries(diary)
			local target_entry = nil
			if current_session and current_session.key ~= "" and type(diary[current_session.key]) == "table" then
				target_entry = diary[current_session.key]
			elseif #sorted > 0 then
				target_entry = sorted[1]
			end
			if target_entry then
				local cur_ep = math.floor(num_or(target_entry.episode, 0))
				local next_ep = if manual_ep_str then math.floor(num_or(manual_ep_str, cur_ep + 1)) else (cur_ep + 1)
				local disp = str_or(target_entry.shiki_name, str_or(target_entry.title, target_entry.key))
				return {
					{
						id = "cmd:set_ep:" .. tostring(next_ep),
						title = "Отметить серию " .. tostring(next_ep) .. " • " .. disp,
						subtitle = "Обновит дневник и отправит на Shikimori (если подключён)",
						badge = "EP " .. tostring(next_ep),
						kind = "video",
						command = "set_episode",
						arg = opvs.json.encode({
							key = target_entry.key,
							title = disp,
							episode = next_ep,
						}),
						score = 80000,
					},
				}
			end
		end

		local items = {}
		local diary = load_diary()
		local tracked_by_id: { [number]: number } = {}
		for _, entry in ipairs(sorted_diary_entries(diary)) do
			local sid = math.floor(num_or(entry.shiki_id, 0))
			if sid > 0 then
				tracked_by_id[sid] = math.floor(num_or(entry.episode, 0))
			end
			local t_low = utf8_lower(str_or(entry.title, "") .. " " .. str_or(entry.shiki_name, ""))
			if #low >= 2 and string.find(t_low, low, 1, true) and #items < 3 then
				table.insert(items, diary_entry_to_item(entry, 75000 - #items * 100))
			end
		end

		if #q < 2 then
			return items
		end

		local api_res, err = search_shiki_animes(q, math.min(limit, 12))
		if not api_res then
			table.insert(items, {
				id = "shiki:search-err",
				title = "Shikimori API недоступен",
				subtitle = (err or "ошибка сети") .. " • проверь зеркала в Настройках плагина",
				badge = "OFFLINE",
				kind = "web_page",
				url = get_api_base(),
				score = 10000,
			})
			return items
		end

		for idx, anime in ipairs(api_res) do
			table.insert(items, {
				id = "shiki:" .. tostring(anime.id),
				title = anime.display,
				subtitle = anime_subtitle(anime, tracked_by_id[anime.id]),
				badge = anime.kind,
				kind = "web_page",
				url = anime.url,
				score = 50000 - idx * 100,
			})
		end

		return items
	end,
})

refresh_watched()

local _, _, saved_nick = get_auth()
opvs.log.info(
	"Shikimori трекер активен (host="
		.. get_api_base()
		.. ", mirrors="
		.. tostring(#get_candidate_bases())
		.. ", auth="
		.. (saved_nick or "local-only")
		.. ")"
)
