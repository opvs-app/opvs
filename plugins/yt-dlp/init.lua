-- Официальный Luau-плагин OPVS: загрузчик видео и аудио на базе yt-dlp.exe.
-- Опциональный ffmpeg.exe в plugins/yt-dlp/bin/ автоматически открывает 1080p / 2K / 4K.

local PLUGIN_DIR = opvs.plugin.dir
local BIN_DIR = PLUGIN_DIR .. "\\bin"
local DEFAULT_DOWNLOADS_DIR = opvs.plugin.downloads_dir

local MAX_RECENT = 12
local META_TIMEOUT_MS = 14000
local DOWNLOAD_TIMEOUT_MS = 900000 -- 15 минут
local META_CACHE_TTL_SEC = 180

local meta_cache = {}
local task_seq = 0

local function now_sec(): number
	if os and os.clock then
		return os.clock()
	end
	return 0
end

local function trim(s: any): string
	if type(s) ~= "string" then
		return ""
	end
	return (string.gsub(s, "^%s*(.-)%s*$", "%1"))
end

local function has_yt_dlp(): boolean
	return opvs.exec.has_bin("yt-dlp.exe")
end

local function has_ffmpeg(): boolean
	return opvs.exec.has_bin("ffmpeg.exe")
end

local function get_downloads_dir(): string
	local saved = opvs.storage.get("downloads_dir")
	if type(saved) == "string" and trim(saved) ~= "" then
		return trim(saved)
	end
	return DEFAULT_DOWNLOADS_DIR
end

local function prefer_mp4_merge(): boolean
	local saved = opvs.storage.get("merge_mp4")
	if type(saved) == "boolean" then
		return saved
	end
	return true
end

local function format_bytes(bytes: any): string
	local n = tonumber(bytes)
	if not n or n <= 0 then
		return ""
	end
	if n >= 1024 * 1024 * 1024 then
		return string.format("%.2f ГБ", n / (1024 * 1024 * 1024))
	elseif n >= 1024 * 1024 then
		return string.format("%.1f МБ", n / (1024 * 1024))
	elseif n >= 1024 then
		return string.format("%.0f КБ", n / 1024)
	end
	return string.format("%.0f Б", n)
end

local function format_speed(bps: any): string
	local n = tonumber(bps)
	if not n or n <= 0 then
		return ""
	end
	if n >= 1024 * 1024 then
		return string.format("%.1f МБ/с", n / (1024 * 1024))
	elseif n >= 1024 then
		return string.format("%.0f КБ/с", n / 1024)
	end
	return string.format("%.0f Б/с", n)
end

local function format_eta(sec: any): string
	local n = tonumber(sec)
	if not n or n < 0 then
		return ""
	end
	local total = math.floor(n)
	local h = math.floor(total / 3600)
	local m = math.floor((total % 3600) / 60)
	local s = total % 60
	if h > 0 then
		return string.format("%d:%02d:%02d", h, m, s)
	end
	return string.format("%02d:%02d", m, s)
end

local function resolution_badge(height: number): string
	if height >= 2160 then
		return "4K"
	elseif height >= 1440 then
		return "2K"
	end
	return tostring(height) .. "P"
end

local function normalize_url(raw: string): string?
	local s = trim(raw)
	if s == "" or string.find(s, "%s") then
		return nil
	end
	local low = string.lower(s)
	if string.sub(low, 1, 7) == "http://" or string.sub(low, 1, 8) == "https://" then
		return s
	end
	-- Допускаем короткие ссылки без схемы вроде youtu.be/... или twitch.tv/...
	if string.match(low, "^[%w%-]+%.[%a][%a]+/.+") then
		return "https://" .. s
	end
	return nil
end

local function estimate_format_bytes(fmt: any, duration: number?): number
	if type(fmt) ~= "table" then
		return 0
	end
	local exact = tonumber(fmt.filesize)
	if exact and exact > 0 then
		return exact
	end
	local approx = tonumber(fmt.filesize_approx)
	if approx and approx > 0 then
		return approx
	end
	local tbr = tonumber(fmt.tbr) or tonumber(fmt.vbr) or tonumber(fmt.abr)
	if tbr and tbr > 0 and duration and duration > 0 then
		return math.floor((tbr * 1000 / 8) * duration)
	end
	return 0
end

local function load_recent_downloads(): { any }
	local saved = opvs.storage.get("recent_downloads")
	if type(saved) == "table" then
		return saved
	end
	return {}
end

local function save_recent_download(title: string, path: string, badge: string)
	if trim(path) == "" then
		return
	end
	local list = load_recent_downloads()
	local updated = {
		{
			title = title,
			path = path,
			badge = badge,
		},
	}
	for _, entry in ipairs(list) do
		if type(entry) == "table" and entry.path ~= path and #updated < MAX_RECENT then
			table.insert(updated, entry)
		end
	end
	pcall(function()
		opvs.storage.set("recent_downloads", updated)
	end)
end

local function build_utility_items(): { any }
	local items = {}
	local yt_ok = has_yt_dlp()
	local ff_ok = has_ffmpeg()
	local dl_dir = get_downloads_dir()

	if not yt_ok then
		table.insert(items, {
			id = "util:ytdlp-missing",
			title = "Компонент yt-dlp.exe не установлен",
			subtitle = "Установи в 1 клик: Настройки → Обновления и Каталог → yt-dlp.exe",
			badge = "SETUP",
			kind = "video",
			command = "open_bin_dir",
			arg = "",
			score = 950,
		})
	end

	table.insert(items, {
		id = "util:downloads",
		title = "Открыть папку загрузок",
		subtitle = dl_dir,
		badge = "DIR",
		kind = "video",
		command = "open_downloads",
		arg = "",
		score = 900,
	})

	if ff_ok then
		table.insert(items, {
			id = "util:ffmpeg-ok",
			title = "FFmpeg подключён — доступны 1080p / 2K / 4K",
			subtitle = "plugins/yt-dlp/bin/ffmpeg.exe",
			badge = "FFMPEG",
			kind = "video",
			command = "open_bin_dir",
			arg = "",
			score = 850,
		})
	else
		table.insert(items, {
			id = "util:ffmpeg-hint",
			title = "Для 1080p / 4K установи FFmpeg в 1 клик",
			subtitle = "Настройки → Обновления и Каталог → FFmpeg для yt-dlp (или положи вручную в bin/)",
			badge = "INFO",
			kind = "video",
			command = "open_bin_dir",
			arg = "",
			score = 850,
		})
	end

	local recent = load_recent_downloads()
	for idx, entry in ipairs(recent) do
		if type(entry) == "table" and type(entry.path) == "string" and entry.path ~= "" then
			table.insert(items, {
				id = "recent:" .. tostring(idx) .. ":" .. entry.path,
				title = entry.title or entry.path,
				subtitle = "Скачано ранее • клик для запуска",
				badge = entry.badge or "FILE",
				kind = if entry.badge == "AUDIO" then "audio" else "video",
				uri = entry.path,
				score = 2000 - idx * 10,
			})
		end
	end

	return items
end

local function fetch_video_meta(url: string): (any?, string?)
	local cached = meta_cache[url]
	local t_now = now_sec()
	if cached and (t_now - cached.at) < META_CACHE_TTL_SEC then
		return cached.data, nil
	end

	local args = {
		"--dump-single-json",
		"--no-playlist",
		"--no-warnings",
		"--skip-download",
		"--no-write-subs",
		"--no-write-auto-subs",
		"--encoding",
		"utf-8",
		"--",
		url,
	}

	local ok_run, out = pcall(function()
		return opvs.exec.run("yt-dlp.exe", args, { timeout_ms = META_TIMEOUT_MS })
	end)
	if not ok_run or type(out) ~= "table" then
		return nil, tostring(out)
	end
	if not out.ok or trim(out.stdout) == "" then
		local err_txt = trim(out.stderr)
		if err_txt == "" then
			err_txt = "yt-dlp не смог получить список форматов (код " .. tostring(out.code) .. ")"
		end
		return nil, err_txt
	end

	local ok_dec, parsed = pcall(function()
		return opvs.json.decode(out.stdout)
	end)
	if not ok_dec or type(parsed) ~= "table" then
		return nil, "Слишком большой ответ метаданных — показаны базовые пресеты"
	end

	meta_cache[url] = {
		at = t_now,
		data = parsed,
	}
	return parsed, nil
end

local function build_fallback_options(url: string, reason: string?, ff_ok: boolean): { any }
	local items = {}
	local sub = if reason and reason ~= "" then reason else url

	if ff_ok then
		local presets = {
			{ label = "Лучшее качество (MP4)", badge = "BEST", fmt = "bv*[ext=mp4]+ba[ext=m4a]/b[ext=mp4]/bv*+ba/b", score = 9500 },
			{ label = "1080p (MP4)", badge = "1080P", fmt = "bv*[height<=1080][ext=mp4]+ba[ext=m4a]/bv*[height<=1080]+ba/b[height<=1080]", score = 9000 },
			{ label = "720p (MP4)", badge = "720P", fmt = "bv*[height<=720][ext=mp4]+ba[ext=m4a]/bv*[height<=720]+ba/b[height<=720]", score = 8500 },
		}
		for idx, p in ipairs(presets) do
			table.insert(items, {
				id = "fb:" .. tostring(idx) .. ":" .. url,
				title = "Скачать: " .. p.label,
				subtitle = sub,
				badge = p.badge,
				kind = "video",
				command = "download",
				arg = opvs.json.encode({
					url = url,
					fmt = p.fmt,
					title = url,
					badge = p.badge,
					merge_mp4 = true,
				}),
				score = p.score,
			})
		end
	else
		table.insert(items, {
			id = "fb:best:" .. url,
			title = "Скачать видео (лучшее готовое со звуком)",
			subtitle = sub,
			badge = "MP4",
			kind = "video",
			command = "download",
			arg = opvs.json.encode({
				url = url,
				fmt = "best[ext=mp4]/best",
				title = url,
				badge = "MP4",
				merge_mp4 = false,
			}),
			score = 9000,
		})
	end

	table.insert(items, {
		id = "fb:audio:" .. url,
		title = "Скачать только аудио (M4A / OPUS)",
		subtitle = sub,
		badge = "AUDIO",
		kind = "audio",
		command = "download",
		arg = opvs.json.encode({
			url = url,
			fmt = "bestaudio[ext=m4a]/bestaudio",
			title = url,
			badge = "AUDIO",
			merge_mp4 = false,
		}),
		score = 8000,
	})

	return items
end

local function build_quality_items(url: string, meta: any): { any }
	local ff_ok = has_ffmpeg()
	local title = trim(meta.title)
	if title == "" then
		title = url
	end
	local uploader = trim(meta.uploader or meta.channel or "")
	local duration = tonumber(meta.duration)
	local subtitle = if uploader ~= "" then (title .. " • " .. uploader) else title

	local formats = if type(meta.formats) == "table" then meta.formats else {}

	local best_audio = nil
	local best_audio_score = -1
	local muxed_by_height = {}
	local video_by_height = {}

	for _, f in ipairs(formats) do
		if type(f) ~= "table" then
			continue
		end
		local vcodec = tostring(f.vcodec or "none")
		local acodec = tostring(f.acodec or "none")
		local has_v = vcodec ~= "none" and vcodec ~= ""
		local has_a = acodec ~= "none" and acodec ~= ""
		local ext = string.lower(tostring(f.ext or ""))
		local height = math.floor(tonumber(f.height) or 0)
		local fps = math.floor(tonumber(f.fps) or 0)
		local tbr = tonumber(f.tbr) or tonumber(f.vbr) or tonumber(f.abr) or 0
		local fmt_id = tostring(f.format_id or "")

		if fmt_id == "" then
			continue
		end

		if not has_v and has_a then
			local abr = tonumber(f.abr) or tbr
			local ext_bonus = if ext == "m4a" then 30 elseif ext == "opus" or ext == "webm" then 15 else 0
			local a_score = abr + ext_bonus
			if a_score > best_audio_score then
				best_audio_score = a_score
				best_audio = f
			end
		elseif has_v and has_a and height > 0 then
			local prev = muxed_by_height[height]
			local mp4_bonus = if ext == "mp4" then 500 else 0
			local cur_rank = mp4_bonus + tbr
			if not prev or cur_rank > prev._rank then
				muxed_by_height[height] = {
					fmt = f,
					_rank = cur_rank,
				}
			end
		elseif has_v and not has_a and height > 0 then
			local prev = video_by_height[height]
			local mp4_bonus = if ext == "mp4" then 400 else 0
			local fps_bonus = if fps >= 50 then 120 else 0
			local cur_rank = mp4_bonus + fps_bonus + tbr
			if not prev or cur_rank > prev._rank then
				video_by_height[height] = {
					fmt = f,
					_rank = cur_rank,
				}
			end
		end
	end

	local audio_bytes = if best_audio then estimate_format_bytes(best_audio, duration) else 0
	local audio_id = if best_audio then tostring(best_audio.format_id) else ""

	local items = {}
	local heights = {}
	local seen_h = {}

	if ff_ok then
		for h in pairs(video_by_height) do
			if not seen_h[h] then
				seen_h[h] = true
				table.insert(heights, h)
			end
		end
	end
	for h in pairs(muxed_by_height) do
		if not seen_h[h] then
			seen_h[h] = true
			table.insert(heights, h)
		end
	end

	table.sort(heights, function(a, b)
		return a > b
	end)

	local max_video_choices = 6
	local added_video = 0
	local direct_play_url = nil

	for _, h in ipairs(heights) do
		if added_video >= max_video_choices then
			break
		end

		local mux_entry = muxed_by_height[h]
		local vid_entry = video_by_height[h]
		local badge = resolution_badge(h)

		if ff_ok and vid_entry and audio_id ~= "" then
			local vf = vid_entry.fmt
			local total_bytes = estimate_format_bytes(vf, duration) + audio_bytes
			local size_str = format_bytes(total_bytes)
			local fps = math.floor(tonumber(vf.fps) or 0)
			local fps_str = if fps >= 50 then (" " .. tostring(fps) .. "fps") else ""
			local label = tostring(h) .. "p" .. fps_str .. " MP4"
			if size_str ~= "" then
				label = label .. " • ~" .. size_str
			end

			table.insert(items, {
				id = "dl:v:" .. tostring(h) .. ":" .. url,
				title = label,
				subtitle = subtitle,
				duration_sec = duration,
				badge = badge,
				kind = "video",
				command = "download",
				arg = opvs.json.encode({
					url = url,
					fmt = tostring(vf.format_id) .. "+" .. audio_id .. "/best[height<=" .. tostring(h) .. "]",
					title = title,
					badge = badge,
					merge_mp4 = true,
				}),
				score = 50000 + h,
			})
			added_video += 1
		elseif mux_entry then
			local mf = mux_entry.fmt
			local ext_up = string.upper(tostring(mf.ext or "MP4"))
			local size_str = format_bytes(estimate_format_bytes(mf, duration))
			local label = tostring(h) .. "p " .. ext_up
			if size_str ~= "" then
				label = label .. " • ~" .. size_str
			end
			if not direct_play_url and type(mf.url) == "string" and mf.url ~= "" then
				direct_play_url = mf.url
			end

			table.insert(items, {
				id = "dl:m:" .. tostring(h) .. ":" .. url,
				title = label,
				subtitle = subtitle,
				duration_sec = duration,
				badge = badge,
				kind = "video",
				command = "download",
				arg = opvs.json.encode({
					url = url,
					fmt = tostring(mf.format_id),
					title = title,
					badge = badge,
					merge_mp4 = false,
				}),
				score = 45000 + h,
			})
			added_video += 1
		end
	end

	-- Если сайт отдал единый поток без таблицы formats (например, прямой HLS/MP4)
	if added_video == 0 then
		local best_fmt = if ff_ok then "bv*[ext=mp4]+ba[ext=m4a]/best" else "best[ext=mp4]/best"
		table.insert(items, {
			id = "dl:default:" .. url,
			title = "Скачать видео (лучшее качество)",
			subtitle = subtitle,
			duration_sec = duration,
			badge = "VIDEO",
			kind = "video",
			command = "download",
			arg = opvs.json.encode({
				url = url,
				fmt = best_fmt,
				title = title,
				badge = "VIDEO",
				merge_mp4 = ff_ok,
			}),
			score = 45000,
		})
		if type(meta.url) == "string" and meta.url ~= "" then
			direct_play_url = meta.url
		end
	end

	-- Опция «Только аудио»
	if best_audio then
		local a_ext = string.upper(tostring(best_audio.ext or "M4A"))
		local abr = math.floor(tonumber(best_audio.abr) or tonumber(best_audio.tbr) or 0)
		local a_size = format_bytes(audio_bytes)
		local a_label = "Только аудио (" .. a_ext .. (if abr > 0 then (" • " .. tostring(abr) .. "k") else "") .. ")"
		if a_size ~= "" then
			a_label = a_label .. " • ~" .. a_size
		end
		table.insert(items, {
			id = "dl:audio:" .. url,
			title = a_label,
			subtitle = subtitle,
			duration_sec = duration,
			badge = "AUDIO",
			kind = "audio",
			command = "download",
			arg = opvs.json.encode({
				url = url,
				fmt = tostring(best_audio.format_id),
				title = title,
				badge = "AUDIO",
				merge_mp4 = false,
			}),
			score = 35000,
		})
	end

	-- Бонус: если есть прямой готовый поток со звуком, можно сразу открыть в libmpv
	if direct_play_url then
		table.insert(items, {
			id = "play:native:" .. url,
			title = "Открыть поток нативно в libmpv",
			subtitle = subtitle,
			duration_sec = duration,
			badge = "PLAY",
			kind = "stream",
			uri = direct_play_url,
			score = 25000,
		})
	end

	if not ff_ok then
		table.insert(items, {
			id = "hint:ffmpeg:" .. url,
			title = "Нужны 1080p / 4K? Установи FFmpeg в Настройках → Обновления и Каталог",
			subtitle = "Клик откроет папку плагина (bin/), если хочешь положить вручную",
			badge = "FFMPEG",
			kind = "video",
			command = "open_bin_dir",
			arg = "",
			score = 10000,
		})
	end

	table.insert(items, {
		id = "util:dir:" .. url,
		title = "Папка загрузок: " .. get_downloads_dir(),
		subtitle = "Открыть в Проводнике",
		badge = "DIR",
		kind = "video",
		command = "open_downloads",
		arg = "",
		score = 5000,
	})

	return items
end

-- Команда скачивания с живым прогрессом в PluginTaskBar
opvs.commands.register("download", function(raw_arg)
	local ok_dec, req = pcall(function()
		return opvs.json.decode(raw_arg)
	end)
	if not ok_dec or type(req) ~= "table" or type(req.url) ~= "string" then
		opvs.player.toast("Некорректные параметры загрузки")
		return
	end

	local url = normalize_url(req.url)
	if not url then
		opvs.player.toast("Некорректная ссылка для загрузки")
		return
	end

	task_seq += 1
	local task_id = "dl-" .. tostring(task_seq)
	local title = trim(req.title)
	if title == "" then
		title = url
	end
	local badge = trim(req.badge)
	if badge == "" then
		badge = "FILE"
	end
	local dl_dir = get_downloads_dir()
	local ff_ok = has_ffmpeg()

	opvs.tasks.update({
		id = task_id,
		title = title,
		detail = "Подготовка загрузки...",
		progress = -1,
		status = "running",
		can_cancel = true,
	})

	local args = {
		"--no-playlist",
		"--no-warnings",
		"--newline",
		"--no-simulate",
		"--encoding",
		"utf-8",
		"-P",
		dl_dir,
		"-o",
		"%(title).140B [%(id)s].%(ext)s",
		"--progress-template",
		"download:OPVS_PROG|%(progress.downloaded_bytes)s|%(progress.total_bytes)s|%(progress.total_bytes_estimate)s|%(progress.speed)s|%(progress.eta)s",
		"--progress-template",
		"postprocess:OPVS_POST|%(progress.status)s",
		"--print",
		"after_move:OPVS_FILE|%(filepath)s",
	}

	if ff_ok then
		table.insert(args, "--ffmpeg-location")
		table.insert(args, BIN_DIR)
	end

	if type(req.fmt) == "string" and trim(req.fmt) ~= "" then
		table.insert(args, "-f")
		table.insert(args, trim(req.fmt))
	end

	if ff_ok and req.merge_mp4 == true and prefer_mp4_merge() then
			table.insert(args, "--merge-output-format")
			table.insert(args, "mp4")
		end

	table.insert(args, "--")
	table.insert(args, url)

	local final_path: string? = nil
	local last_ui_push = 0

	local res = opvs.exec.run_stream("yt-dlp.exe", args, function(line)
		local clean = trim(line)
		if clean == "" then
			return
		end

		if string.sub(clean, 1, 10) == "OPVS_FILE|" then
			local path = trim(string.sub(clean, 11))
			if path ~= "" then
				final_path = path
			end
			return
		end

		if string.sub(clean, 1, 10) == "OPVS_POST|" then
			opvs.tasks.update({
				id = task_id,
				title = title,
				detail = "Сборка файла (FFmpeg)...",
				progress = -1,
				status = "running",
				can_cancel = true,
			})
			return
		end

		if string.sub(clean, 1, 10) == "OPVS_PROG|" then
			local t_now = now_sec()
			if t_now - last_ui_push < 0.12 then
				return
			end
			last_ui_push = t_now

			local dl_s, tot_s, est_s, spd_s, eta_s =
				string.match(clean, "^OPVS_PROG|([^|]*)|([^|]*)|([^|]*)|([^|]*)|([^|]*)$")
			local dl_n = tonumber(dl_s) or 0
			local tot_n = tonumber(tot_s) or tonumber(est_s) or 0

			local frac = -1
			local parts = {}
			if tot_n > 0 then
				frac = math.min(1, math.max(0, dl_n / tot_n))
				table.insert(parts, string.format("%.0f%%", frac * 100))
				local dl_lbl = format_bytes(dl_n)
				local tot_lbl = format_bytes(tot_n)
				if dl_lbl ~= "" and tot_lbl ~= "" then
					table.insert(parts, dl_lbl .. " / " .. tot_lbl)
				end
			elseif dl_n > 0 then
				table.insert(parts, format_bytes(dl_n))
			end

			local spd_lbl = format_speed(spd_s)
			if spd_lbl ~= "" then
				table.insert(parts, spd_lbl)
			end
			local eta_lbl = format_eta(eta_s)
			if eta_lbl ~= "" then
				table.insert(parts, "ETA " .. eta_lbl)
			end

			opvs.tasks.update({
				id = task_id,
				title = title,
				detail = if #parts > 0 then table.concat(parts, " • ") else "Загрузка...",
				progress = frac,
				status = "running",
				can_cancel = true,
			})
		end
	end, { timeout_ms = DOWNLOAD_TIMEOUT_MS })

	if res.cancelled or opvs.tasks.is_cancelled() then
		opvs.tasks.update({
			id = task_id,
			title = title,
			detail = "Загрузка отменена",
			progress = 0,
			status = "cancelled",
			can_cancel = false,
		})
		opvs.player.toast("Загрузка отменена")
		return
	end

	if res.ok then
		local out_path = final_path or dl_dir
		if final_path then
			save_recent_download(title, final_path, badge)
		end
		opvs.tasks.update({
			id = task_id,
			title = title,
			detail = "Готово • " .. badge,
			progress = 1,
			status = "done",
			can_cancel = false,
			result_path = out_path,
		})
		opvs.player.toast("Скачано: " .. title)
	else
		local err_line = "Ошибка yt-dlp (код " .. tostring(res.code) .. ")"
		if type(res.stderr) == "string" and trim(res.stderr) ~= "" then
			for ln in string.gmatch(res.stderr, "[^\r\n]+") do
				local cl = trim(ln)
				if cl ~= "" then
					err_line = cl
				end
			end
		end
		opvs.tasks.update({
			id = task_id,
			title = title,
			detail = err_line,
			progress = 0,
			status = "error",
			can_cancel = false,
		})
		opvs.player.toast("Ошибка загрузки: " .. err_line)
	end
end)

opvs.commands.register("open_downloads", function()
	opvs.player.open_path(get_downloads_dir())
end)

opvs.commands.register("open_bin_dir", function()
	opvs.player.open_path(PLUGIN_DIR)
	opvs.player.toast("Положи ffmpeg.exe в папку bin внутри открытого каталога")
end)

opvs.commands.register("on_downloads_dir_changed", function()
	opvs.player.toast("Папка загрузок: " .. get_downloads_dir())
end)

opvs.commands.register("clear_recent", function()
	pcall(function()
		opvs.storage.remove("recent_downloads")
	end)
	opvs.player.toast("История загрузок yt-dlp очищена")
end)

-- Регистрация изолированного провайдера Омнибокса (в «Все» не лезет)
opvs.providers.register({
	name_ru = "Скачать",
	name_en = "Download",
	prefix = "dl:",
	icon_id = "download",
	placeholder_ru = "Вставьте ссылку на видео/аудио (YouTube, Twitch, VK, TikTok...)",
	placeholder_en = "Paste video/audio URL (YouTube, Twitch, VK, TikTok...)",
	explicit_only = true,
	priority = 60,
	home_feed = function(_limit)
		return build_utility_items()
	end,
	search = function(query, _limit)
		local url = normalize_url(query)
		if not url then
			return build_utility_items()
		end

		local meta, err = fetch_video_meta(url)
		if not meta then
			opvs.log.warn("yt-dlp meta fallback: " .. tostring(err))
			return build_fallback_options(url, err, has_ffmpeg())
		end

		return build_quality_items(url, meta)
	end,
})

opvs.log.info(
	"yt-dlp загрузчик активен (ffmpeg=" .. tostring(has_ffmpeg()) .. ", downloads=" .. get_downloads_dir() .. ")"
)
