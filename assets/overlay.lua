-- GameStream: painel de controles dentro da janela do vídeo (mpv).
--   * Barra embaixo (aparece ao mexer o mouse): som, zoom, reações, chat, clipe, estatísticas e
--     tela cheia. Usa as cores, a fonte e os ícones do tema escolhido no app.
--   * Scroll: zoom no ponto onde o mouse está (cima = aproxima, baixo = afasta).
--   * Arrastar com o botão esquerdo (com zoom): move a imagem.
--   * Botão do meio / Backspace: restaura o tamanho original.
--   * Duplo clique / F: tela cheia.
--   * I: fixa as estatísticas (ping, FPS, perda, Mbps) no canto da tela.
--   * Enter: escrever no chat · 1 a 6: reações (aparecem para todos na hora).
--   * Botão direito: aponta um lugar no vídeo para todos (some em ~1 s).
--   * Segurar o botão direito e arrastar: desenha um traço rápido para todos (some em ~2,5 s).
-- O volume é guardado em user-data/gs/* e o GameStream (que toca o áudio) acompanha pela IPC.

local mode = mp.get_opt("gs-mode") or "viewer" -- "viewer" | "preview"
local en = mp.get_opt("gs-lang") == "en"
local function L(pt, eng) return en and eng or pt end
local has_audio = mode == "viewer"

-- ---------- tema (vem do app; muda na hora quando a pessoa troca) ----------

local F_TXT, F_SEMI, F_ICON = "Inter", "Inter SemiBold", "Phosphor"
local WHITE, BLACK = "&HFFFFFF&", "&H000000&"

local function hex(s)
    return string.format("&H%s%s%s&", s:sub(5, 6), s:sub(3, 4), s:sub(1, 2)):upper()
end

-- Mistura uma cor com branco (0 = igual, 1 = branco).
local function lighten(s, k)
    local o = ""
    for i = 5, 1, -2 do
        local v = tonumber(s:sub(i, i + 1), 16) or 0
        o = o .. string.format("%02X", math.floor(v + (255 - v) * k + 0.5))
    end
    return "&H" .. o .. "&"
end

-- "destaque-texto nele-ao vivo-fundo-cartão-borda-apagado-botão+-texto-claro(0/1)-arredondamento"
local T = {}
local function set_theme(spec)
    local p = {}
    for v in tostring(spec or ""):gmatch("[^-]+") do p[#p + 1] = v end
    if #p < 11 then return false end
    T = {
        accent = hex(p[1]), on_accent = hex(p[2]), live = hex(p[3]), bg = hex(p[4]), card = hex(p[5]),
        border = hex(p[6]), muted = hex(p[7]), hover = hex(p[8]), text = hex(p[9]),
        light = p[10] == "1", radius = tonumber(p[11]) or 10,
        -- Destaque para texto solto em cima do vídeo (contorno preto): claro o bastante em todo tema.
        accent_video = p[10] == "1" and lighten(p[1], 0.45) or hex(p[1]),
    }
    return true
end
if not set_theme(mp.get_opt("gs-theme")) then
    set_theme("ff6b3d-1a0d07-ff3b5c-121316-1b1d22-2a2d34-8b8f99-31353d-ececef-0-10")
end

-- Tamanho dos controles acompanha a escala do Windows (100%, 125%, 150%...).
local S = 1
local function update_scale()
    S = math.max(1, math.min(3, mp.get_property_number("display-hidpi-scale", 1) or 1))
end
local function px(v) return math.floor(v * S + 0.5) end

-- ---------- desenho (ASS) ----------

-- Transparência: `a` 0 = opaco, 255 = invisível; `k` = quanto do painel já apareceu (0 a 1).
local function alpha(a, k) return math.floor(255 - (255 - (a or 0)) * (k or 1) + 0.5) end

-- Retângulo de cantos redondos. Coordenadas em 1/8 de pixel (\p4) para as curvas ficarem lisas.
local function rrect(x, y, w, h, r, c, a, extra)
    r = math.max(0, math.min(r, w / 2, h / 2))
    local q = r * 0.4477
    local function n(v) return math.floor(v * 8 + 0.5) end
    local path
    if r < 0.5 then
        path = string.format("m 0 0 l %d 0 %d %d 0 %d", n(w), n(w), n(h), n(h))
    else
        path = string.format(
            "m %d 0 l %d 0 b %d 0 %d %d %d %d l %d %d b %d %d %d %d %d %d l %d %d b %d %d 0 %d 0 %d l 0 %d b 0 %d %d 0 %d 0",
            n(r), n(w - r), n(w - q), n(w), n(q), n(w), n(r), n(w), n(h - r),
            n(w), n(h - q), n(w - q), n(h), n(w - r), n(h), n(r), n(h),
            n(q), n(h), n(h - q), n(h - r), n(r), n(q), n(q), n(r))
    end
    return string.format("{\\an7\\pos(%.1f,%.1f)\\bord0\\shad0%s\\1c%s\\1a&H%02X&\\p4}%s{\\p0}",
        x, y, extra or "", c, a or 0, path)
end

-- Cartão do tema: sombra suave, borda de 1 pixel e fundo.
local function card(x, y, w, h, r, k)
    return table.concat({
        rrect(x, y + px(2), w, h, r, BLACK, alpha(0x90, k), string.format("\\blur%d", px(6))),
        rrect(x - 1, y - 1, w + 2, h + 2, r + 1, T.border, alpha(0, k)),
        rrect(x, y, w, h, r, T.card, alpha(0, k)),
    }, "\n")
end

-- `size` = tamanho da letra em pixels (o ASS mede a altura da linha: 1,43x na Inter).
local function label(x, y, s, size, c, an, font, a)
    return string.format("{\\an%d\\pos(%.1f,%.1f)\\bord0\\shad0\\b0\\fs%.1f\\fn%s\\1c%s\\1a&H%02X&}%s",
        an or 5, x, y, size * 1.43, font or F_SEMI, c, a or 0, s)
end

local function icon(x, y, s, size, c, a)
    return string.format("{\\an5\\pos(%.1f,%.1f)\\bord0\\shad0\\b0\\fs%.1f\\fn%s\\1c%s\\1a&H%02X&}%s", x, y, size, F_ICON, c, a or 0, s)
end

-- Largura de um texto na tela, medida pelo próprio mpv.
local ruler = mp.create_osd_overlay("ass-events")
ruler.compute_bounds, ruler.hidden = true, true
local widths, widths_n = {}, 0
local function text_w(s, size, font)
    -- Mede no tamanho real da janela: noutra escala o arredondamento das letras muda a largura.
    local d = mp.get_property_native("osd-dimensions")
    if not d or not d.w or d.w <= 0 or d.h <= 0 then return #s * size * 0.56 end
    if ruler.res_x ~= d.w or ruler.res_y ~= d.h then
        ruler.res_x, ruler.res_y = d.w, d.h
        widths, widths_n = {}, 0
    end
    local key = (font or F_SEMI) .. size .. "|" .. s
    if widths[key] then return widths[key] end
    ruler.data = label(0, d.h / 2, s, size, WHITE, 4, font)
    local r = ruler:update()
    local w = r and r.x1 and r.x0 and r.x1 > r.x0 and (r.x1 - r.x0)
    if not w then return #s * size * 0.56 end
    if widths_n > 200 then widths, widths_n = {}, 0 end
    widths[key], widths_n = w, widths_n + 1
    return w
end

-- Etiqueta (cartão pequeno com texto). `ax`: 0 = x é a esquerda, 0.5 = o centro, 1 = a direita.
local function pill(x, y, s, size, ax, k, c)
    local w, h = text_w(s, size) + px(16), math.floor(size * 2.1 + 0.5)
    x = math.floor(x - w * (ax or 0) + 0.5)
    return card(x, y, w, h, math.min(T.radius * 0.8 * S, h / 2), k) .. "\n"
        .. label(x + w / 2, y + h / 2, s, size, c or T.text, 5, nil, alpha(0, k)), w, h
end

local MAX_ZOOM = 3 -- log2: 2^3 = 800%
local overlay = mp.create_osd_overlay("ass-events")
local buttons = {}
local last_move = 0
local mouse = { x = -1, y = -1, hover = false }
local drag = nil -- { kind = "pan"|"vol", ... }

local volume = 1.0
local muted = false
local stats = ""      -- "Ping 12 ms · 60 FPS · Perda 0.0% · 11.8 Mbps" (vem do GameStream)
local pinned = false  -- estatísticas fixas no canto (tecla I)

mp.observe_property("user-data/gs/stats", "native", function(_, v)
    if type(v) == "string" then stats = v end
end)

if has_audio then
    mp.set_property_native("user-data/gs/volume", volume)
    mp.set_property_native("user-data/gs/muted", muted)
    mp.observe_property("user-data/gs/volume", "native", function(_, v)
        if type(v) == "number" then volume = v end
    end)
    mp.observe_property("user-data/gs/muted", "native", function(_, v)
        if type(v) == "boolean" then muted = v end
    end)
end

local function set_volume(v)
    volume = math.max(0, math.min(2, v))
    mp.set_property_native("user-data/gs/volume", volume)
    if muted and volume > 0 then
        muted = false
        mp.set_property_native("user-data/gs/muted", false)
    end
end

local function toggle_mute()
    muted = not muted
    mp.set_property_native("user-data/gs/muted", muted)
end

-- ---------- zoom ----------

local function dims()
    local d = mp.get_property_native("osd-dimensions")
    if not d or not d.w or d.w <= 0 then return nil end
    return d
end

local function clamp_center(c, size, win)
    if size <= win then return win / 2 end
    local m = (size - win) / 2
    return math.max(win / 2 - m, math.min(win / 2 + m, c))
end

-- Aplica zoom `nz` (log2) mantendo o ponto (mx, my) da tela parado.
local function zoom_to(nz, mx, my)
    local d = dims()
    if not d then return end
    local z = mp.get_property_number("video-zoom", 0)
    nz = math.max(0, math.min(MAX_ZOOM, nz))
    local vw, vh = d.w - d.ml - d.mr, d.h - d.mt - d.mb
    if vw <= 0 or vh <= 0 then return end
    mx = mx or d.w / 2
    my = my or d.h / 2
    local ux, uy = (mx - d.ml) / vw, (my - d.mt) / vh
    local k = 2 ^ (nz - z)
    local nvw, nvh = vw * k, vh * k
    local cx = clamp_center(mx - ux * nvw + nvw / 2, nvw, d.w)
    local cy = clamp_center(my - uy * nvh + nvh / 2, nvh, d.h)
    mp.set_property_number("video-zoom", nz)
    mp.set_property_number("video-pan-x", (cx - d.w / 2) / nvw)
    mp.set_property_number("video-pan-y", (cy - d.h / 2) / nvh)
end

local function zoom_step(dir, mx, my)
    local z = mp.get_property_number("video-zoom", 0)
    zoom_to(z + dir * math.log(1.25) / math.log(2), mx, my)
end

local function reset_zoom()
    mp.set_property_number("video-zoom", 0)
    mp.set_property_number("video-pan-x", 0)
    mp.set_property_number("video-pan-y", 0)
end

local function col(r, g, b) return string.format("&H%02X%02X%02X&", b, g, r) end

local function inside(b, x, y)
    return x >= b.x and x <= b.x + b.w and y >= b.y and y <= b.y + b.h
end

local REACTIONS = { "👍", "😂", "🔥", "❤", "😮", "GG" }
local input_ok, input = pcall(require, "mp.input")
local bar = nil           -- { x, y, w, h } da barra na tela (nil = escondida)
local react_box = nil     -- idem, da caixinha de reações
local react_open = false
local fade = 0            -- 0 = escondida, 1 = visível
local last_data = nil

local function speaker_icon()
    if muted then return "\238\145\156" end
    if volume <= 0.001 then return "\238\145\142" end
    return volume < 0.5 and "\238\145\140" or "\238\145\138"
end

-- Botões da barra, da esquerda para a direita. `need` = largura da janela a partir da qual o item
-- aparece (janela pequena fica só com o essencial).
local function bar_items(win_w)
    local all = {}
    local function add(it) if win_w >= (it.need or 0) * S then all[#all + 1] = it end end
    if has_audio then
        add({ id = "mute", icon = speaker_icon(), color = muted and "live" or nil, tip = muted and L("Ativar som", "Unmute") or L("Silenciar", "Mute"), key = "M" })
        add({ id = "vol", w = 104, need = 380 })
        add({ id = "voltxt", w = 46, need = 480 })
        add({ id = "sep" })
    end
    add({ id = "zout", icon = "\238\140\142", tip = L("Afastar", "Zoom out"), need = 620 })
    add({ id = "zreset", w = 50, tip = L("Tamanho original", "Original size"), key = L("botão do meio", "middle button"), need = 620 })
    add({ id = "zin", icon = "\238\140\144", tip = L("Aproximar", "Zoom in"), key = L("roda do mouse", "mouse wheel"), need = 620 })
    add({ id = "sep", need = 620 })
    add({ id = "react", icon = "\238\144\182", active = react_open, tip = L("Reações", "Reactions"), key = L("1 a 6", "1 to 6") })
    if input_ok then
        add({ id = "chat", icon = "\238\133\174", tip = L("Escrever no chat", "Write in chat"), key = "Enter" })
    end
    if mode == "viewer" then
        add({ id = "clip", icon = "\238\171\160", tip = L("Salvar os últimos 30 s", "Save the last 30 s"), need = 300 })
    end
    if stats ~= "" then
        add({ id = "info", icon = "\238\133\144", active = pinned, tip = pinned and L("Soltar estatísticas", "Unpin stats") or L("Fixar estatísticas", "Pin stats"), key = "I", need = 340 })
    end
    local fs = mp.get_property_native("fullscreen")
    add({ id = "fs", icon = fs and "\238\135\142" or "\238\135\144", tip = fs and L("Sair da tela cheia", "Exit fullscreen") or L("Tela cheia", "Fullscreen"), key = "F" })
    return all
end

local function put(data)
    if data == last_data then return end
    last_data = data
    overlay.data = data
    overlay:update()
end

local function render()
    local d = dims()
    if not d then return end
    if overlay.res_x ~= d.w or overlay.res_y ~= d.h then
        overlay.res_x, overlay.res_y = d.w, d.h
        last_data = nil
    end
    local k = fade
    local ass = {}
    buttons, bar, react_box = {}, nil, nil

    -- Estatísticas no canto superior direito (o esquerdo é dos avatares): junto com a barra, ou
    -- sempre, quando fixadas.
    local sk = pinned and 1 or k
    if stats ~= "" and sk > 0 then
        ass[#ass + 1] = (pill(d.w - px(14), px(14), stats, px(13), 1, sk))
    end
    if k <= 0 then
        put(table.concat(ass, "\n"))
        return
    end

    local BTN, H, pad, gap = px(36), px(52), px(8), px(4)
    local items = bar_items(d.w)
    local total = pad * 2
    for i, it in ipairs(items) do
        it.pw = it.id == "sep" and px(9) or px(it.w or 36)
        total = total + it.pw + (i > 1 and gap or 0)
    end
    -- Sobe um pouquinho enquanto aparece.
    local x0 = math.floor((d.w - total) / 2)
    local y0 = d.h - H - px(20) + math.floor((1 - k) * px(8) + 0.5)
    bar = { x = x0, y = y0, w = total, h = H }
    local br = T.radius * 0.8 * S -- cantos dos botões
    ass[#ass + 1] = card(x0, y0, total, H, br + pad, k)
    local cy = y0 + H / 2
    local x = x0 + pad
    local zpct = math.floor(2 ^ mp.get_property_number("video-zoom", 0) * 100 + 0.5)
    local tip, tip_x
    for _, it in ipairs(items) do
        local cx = x + it.pw / 2
        if it.id == "sep" then
            ass[#ass + 1] = rrect(math.floor(cx), cy - px(10), math.max(1, px(1)), px(20), 0, T.border, alpha(0, k))
        else
            local b = { id = it.id, x = x, y = cy - BTN / 2, w = it.pw, h = BTN }
            buttons[#buttons + 1] = b
            local hov = mouse.hover and not drag and inside(b, mouse.x, mouse.y)
            if it.id == "vol" then
                -- Trilho com folga nas pontas (o botão redondo não encosta nos vizinhos).
                b.tx, b.tw = x + px(6), it.pw - px(12)
                local on = drag and drag.kind == "vol"
                local fw = b.tw * (muted and 0 or volume) / 2
                ass[#ass + 1] = rrect(b.tx, cy - px(2), b.tw, px(4), px(2), T.hover, alpha(0, k))
                ass[#ass + 1] = rrect(b.tx + b.tw / 2 - px(1), cy - px(5), px(2), px(10), px(1), T.hover, alpha(0, k))
                if fw > 1 then ass[#ass + 1] = rrect(b.tx, cy - px(2), fw, px(4), px(2), T.accent, alpha(0, k)) end
                local kr = (hov or on) and px(7) or px(6)
                ass[#ass + 1] = rrect(b.tx + fw - kr, cy - kr, kr * 2, kr * 2, kr, muted and T.muted or T.accent, alpha(0, k))
            elseif it.id == "voltxt" then
                ass[#ass + 1] = label(cx, cy, (muted and 0 or math.floor(volume * 100 + 0.5)) .. "%", px(13), T.muted, 5, nil, alpha(0, k))
            else
                if it.active then
                    ass[#ass + 1] = rrect(b.x, b.y, b.w, b.h, br, T.accent, alpha(0, k))
                elseif hov then
                    ass[#ass + 1] = rrect(b.x, b.y, b.w, b.h, br, T.hover, alpha(0, k))
                end
                local c = it.active and T.on_accent or (it.color and T[it.color]) or T.text
                if it.id == "zreset" then
                    ass[#ass + 1] = label(cx, cy, zpct .. "%", px(13), zpct > 100 and T.accent or (hov and T.text or T.muted), 5, nil, alpha(0, k))
                else
                    ass[#ass + 1] = icon(cx, cy, it.icon, px(20), c, alpha(0, k))
                end
                if hov then tip, tip_x = it.key and (it.tip .. "  (" .. it.key .. ")") or it.tip, cx end
            end
            if it.id == "react" and react_open then
                -- Caixinha com as 6 reações, em cima do botão.
                local n, bw = #REACTIONS, px(40)
                local rw, rh = n * bw + pad * 2, px(52)
                local rx = math.floor(math.max(px(8), math.min(d.w - rw - px(8), cx - rw / 2)))
                local ry = y0 - rh - px(8)
                react_box = { x = rx, y = ry, w = rw, h = rh + px(8) }
                ass[#ass + 1] = card(rx, ry, rw, rh, br + pad, k)
                for i, r in ipairs(REACTIONS) do
                    local e = { id = "r" .. i, react = r, x = rx + pad + (i - 1) * bw, y = ry + (rh - bw) / 2, w = bw, h = bw }
                    buttons[#buttons + 1] = e
                    if mouse.hover and inside(e, mouse.x, mouse.y) then
                        ass[#ass + 1] = rrect(e.x, e.y, e.w, e.h, br, T.hover, alpha(0, k))
                    end
                    if r == "GG" then
                        ass[#ass + 1] = label(e.x + bw / 2, e.y + bw / 2, r, px(15), T.text, 5, nil, alpha(0, k))
                    else
                        ass[#ass + 1] = string.format("{\\an5\\pos(%.1f,%.1f)\\bord0\\shad0\\fs%d\\fnSegoe UI Emoji\\1c%s\\1a&H%02X&}%s",
                            e.x + bw / 2, e.y + bw / 2, px(26), T.text, alpha(0, k), r)
                    end
                end
            end
        end
        x = x + it.pw + gap
    end
    -- Dica do botão (nome e atalho); com zoom e sem botão embaixo do mouse, como mover a imagem.
    if not react_open then
        local s, ax = tip, tip_x
        if not s and zpct > 100 and not drag then
            s, ax = L("Arraste para mover a imagem", "Drag to move the picture"), x0 + total / 2
        end
        if s then
            local w = text_w(s, px(13)) + px(20)
            ax = math.max(px(8) + w / 2, math.min(d.w - px(8) - w / 2, ax))
            ass[#ass + 1] = (pill(ax, y0 - px(36), s, px(13), 0.5, k))
        end
    end
    put(table.concat(ass, "\n"))
end

local function panel_hit(x, y)
    for _, b in ipairs(buttons) do
        if inside(b, x, y) then return b end
    end
    return nil
end

local function over_panel(x, y)
    return (bar ~= nil and inside(bar, x, y)) or (react_box ~= nil and inside(react_box, x, y))
end

-- 0 a 200%, com um "ímã" nos 100% (volume normal).
local function vol_from_x(b, x)
    local v = (x - b.tx) / b.tw * 2
    if math.abs(v - 1) < 0.05 then v = 1 end
    set_volume(v)
end

-- O mpv move a janela quando você clica e arrasta no vídeo ("window-dragging"). Isso é útil no vídeo
-- normal, mas atrapalha no painel (arrastar o volume levava a janela junto) e com zoom (o arraste
-- serve para mover a imagem). Liga/desliga conforme onde o mouse está, ANTES do clique acontecer.
local win_drag = true
local function update_window_dragging()
    local zoomed = mp.get_property_number("video-zoom", 0) > 0
    local want = not (drag ~= nil or zoomed or over_panel(mouse.x, mouse.y))
    if want ~= win_drag then
        win_drag = want
        mp.set_property_bool("window-dragging", want)
    end
end

local function wanted()
    return (mp.get_time() - last_move < 2.5) or (mouse.hover and over_panel(mouse.x, mouse.y)) or drag ~= nil
end

local function refresh()
    render()
    update_window_dragging()
end

-- Aparecer/sumir suave: o relógio rápido só roda durante a transição.
local anim
local anim_last = 0
anim = mp.add_periodic_timer(1 / 60, function()
    local now = mp.get_time()
    local step = math.min(0.1, now - anim_last)
    anim_last = now
    local show = wanted()
    fade = show and math.min(1, fade + step / 0.12) or math.max(0, fade - step / 0.2)
    if fade == 0 then react_open = false end
    refresh()
    if fade == (show and 1 or 0) then anim:kill() end
end)
anim:kill()

local function tick()
    if fade ~= (wanted() and 1 or 0) and not anim:is_enabled() then
        anim_last = mp.get_time()
        anim:resume()
    end
    refresh()
end

mp.observe_property("user-data/gs/theme", "native", function(_, v)
    if set_theme(v) then refresh() end
end)
mp.observe_property("display-hidpi-scale", "native", function() update_scale(); refresh() end)

mp.observe_property("mouse-pos", "native", function(_, m)
    if not m then return end
    mouse = m
    last_move = mp.get_time()
    if drag and drag.kind == "vol" then
        vol_from_x(drag.b, m.x)
    elseif drag and drag.kind == "pan" then
        local d = dims()
        if d then
            local z = mp.get_property_number("video-zoom", 0)
            local vw, vh = d.w - d.ml - d.mr, d.h - d.mt - d.mb
            local cx = clamp_center(drag.cx + (m.x - drag.x), vw, d.w)
            local cy = clamp_center(drag.cy + (m.y - drag.y), vh, d.h)
            if z > 0 then
                mp.set_property_number("video-pan-x", (cx - d.w / 2) / vw)
                mp.set_property_number("video-pan-y", (cy - d.h / 2) / vh)
            end
        end
    end
    tick()
end)

mp.add_periodic_timer(0.2, tick)

local open_chat -- definido junto com o chat, mais abaixo
local function react(r) mp.commandv("script-message", "gs-out-react", r) end

local function on_click(e)
    if e.event == "up" then
        drag = nil
        return
    end
    if e.event ~= "down" then return end
    local b = panel_hit(mouse.x, mouse.y)
    if b then
        if b.id == "mute" then toggle_mute()
        elseif b.id == "vol" then drag = { kind = "vol", b = b }; vol_from_x(b, mouse.x)
        elseif b.id == "zin" then zoom_step(1)
        elseif b.id == "zout" then zoom_step(-1)
        elseif b.id == "zreset" then reset_zoom()
        elseif b.id == "fs" then mp.commandv("cycle", "fullscreen")
        elseif b.id == "clip" then mp.commandv("script-message", "gs-out-clip", "1")
        elseif b.id == "info" then pinned = not pinned
        elseif b.id == "chat" then open_chat()
        elseif b.id == "react" then react_open = not react_open
        elseif b.react then react(b.react)
        end
        refresh()
        return
    end
    if over_panel(mouse.x, mouse.y) then return end
    if react_open then react_open = false; refresh() end
    if mp.get_property_number("video-zoom", 0) > 0 then
        local d = dims()
        if d then
            local vw, vh = d.w - d.ml - d.mr, d.h - d.mt - d.mb
            drag = { kind = "pan", x = mouse.x, y = mouse.y, cx = d.ml + vw / 2, cy = d.mt + vh / 2 }
        end
    end
end

mp.add_forced_key_binding("MBTN_LEFT", "gs_click", on_click, { complex = true })
mp.add_forced_key_binding("MBTN_LEFT_DBL", "gs_dbl", function()
    if not over_panel(mouse.x, mouse.y) then mp.commandv("cycle", "fullscreen") end
end)

local function wheel(dir)
    return function()
        local b = panel_hit(mouse.x, mouse.y)
        if b and (b.id == "vol" or b.id == "voltxt" or b.id == "mute") then
            set_volume(volume + dir * 0.05)
        else
            zoom_step(dir, mouse.x, mouse.y)
        end
        last_move = mp.get_time()
        refresh()
    end
end

mp.add_forced_key_binding("WHEEL_UP", "gs_wheel_up", wheel(1), { repeatable = true })
mp.add_forced_key_binding("WHEEL_DOWN", "gs_wheel_down", wheel(-1), { repeatable = true })
mp.add_forced_key_binding("MBTN_MID", "gs_reset", function() reset_zoom(); refresh() end)
mp.add_forced_key_binding("BS", "gs_reset_key", function() reset_zoom(); refresh() end)
mp.add_forced_key_binding("f", "gs_fs", function() mp.commandv("cycle", "fullscreen") end)
mp.add_forced_key_binding("i", "gs_info", function() pinned = not pinned; refresh() end)
if has_audio then
    mp.add_forced_key_binding("m", "gs_mute", function() toggle_mute(); last_move = mp.get_time(); refresh() end)
    mp.add_forced_key_binding("9", "gs_vol_down", function() set_volume(volume - 0.05); last_move = mp.get_time(); refresh() end, { repeatable = true })
    mp.add_forced_key_binding("0", "gs_vol_up", function() set_volume(volume + 0.05); last_move = mp.get_time(); refresh() end, { repeatable = true })
end
mp.observe_property("osd-dimensions", "native", function() refresh() end)

-- ---------- chat, reações, lista de quem assiste e status (vêm do GameStream) ----------

local social = mp.create_osd_overlay("ass-events")
social.z = 10
local cover = mp.create_osd_overlay("ass-events") -- capa do "Volto já"
cover.z = -10
local chat_lines = {} -- { from, text, t }
local reacts = {}     -- { r, from, t, x }
local status_text = ""
local typing = false
local CHAT_SECS = 15

-- Texto vindo de outras pessoas: sem comandos ASS.
local function esc(s)
    s = tostring(s or "")
    -- Barra invertida + espaço de largura zero: não forma comandos (\N, \h...).
    s = s:gsub("\\", "\\\226\128\139"):gsub("{", "\\{"):gsub("}", "\\}"):gsub("\n", " ")
    return s
end

mp.register_script_message("gs-chat", function(from, msg)
    chat_lines[#chat_lines + 1] = { from = from or "", text = msg or "", t = mp.get_time() }
    if #chat_lines > 8 then table.remove(chat_lines, 1) end
end)
mp.register_script_message("gs-react", function(from, r)
    if #reacts < 40 then
        reacts[#reacts + 1] = { r = r or "", from = from or "", t = mp.get_time(), x = math.random() }
    end
end)
mp.register_script_message("gs-status", function(s) status_text = s or "" end)

-- Apontar na tela: marcador rápido (some em ~1 s) na posição do vídeo, com o nome de quem apontou.
local pings = {} -- { from, x, y, t }
local PING_SECS = 1.1
mp.register_script_message("gs-ping", function(from, x, y)
    x, y = tonumber(x), tonumber(y)
    if not x or not y then return end
    if #pings >= 12 then table.remove(pings, 1) end
    pings[#pings + 1] = { from = from or "", x = x, y = y, t = mp.get_time() }
end)
-- Desenhos rápidos (traços): { from, pts = {{x, y}...}, t }
local strokes = {}
local DRAW_SECS = 2.5
mp.register_script_message("gs-draw", function(from, s)
    local pts = {}
    for x, y in tostring(s or ""):gmatch("([%d%.]+),([%d%.]+)") do
        pts[#pts + 1] = { tonumber(x), tonumber(y) }
    end
    if #pts < 2 then return end
    if #strokes >= 12 then table.remove(strokes, 1) end
    strokes[#strokes + 1] = { from = from or "", pts = pts, t = mp.get_time() }
end)
local drawing = nil -- traço sendo desenhado agora: { pts = {{u, v}}, x0, y0, moved }

-- Modo privacidade do transmissor: "Volto já" cobrindo o vídeo.
local privacy = nil -- nome do transmissor quando ligado
mp.register_script_message("gs-privacy", function(on, host)
    privacy = (on == "1") and (host or "") or nil
end)

-- Linha (traço) em ASS: ida e volta pelo mesmo caminho, só o contorno aparece.
local function polyline(pts, c, width, alpha)
    if #pts < 2 then return "" end
    local path = { string.format("m %d %d", pts[1][1], pts[1][2]) }
    for i = 2, #pts do path[#path + 1] = string.format("l %d %d", pts[i][1], pts[i][2]) end
    for i = #pts - 1, 1, -1 do path[#path + 1] = string.format("l %d %d", pts[i][1], pts[i][2]) end
    return string.format("{\\an7\\pos(0,0)\\bord%.1f\\shad0\\1a&HFF&\\3c%s\\3a&H%02X&\\p1}%s{\\p0}",
        width, c, alpha or 0, table.concat(path, " "))
end

-- Avatares de quem está na sala (vêm do GameStream como JSON). Fotos: imagens BGRA desenhadas com
-- overlay-add; quem não tem foto ganha um círculo colorido com a inicial.
local utils = require("mp.utils")
local members = {}
local extra_members, members_bottom = 0, 0
local MAX_SHOWN = 10
local used_overlays = 0

local function circle(cx, cy, r, c, alpha)
    local k = r * 0.5523
    return string.format("{\\an7\\pos(0,0)\\bord0\\shad0\\1c%s\\1a&H%02X&\\p1}m %d %d b %d %d %d %d %d %d b %d %d %d %d %d %d b %d %d %d %d %d %d b %d %d %d %d %d %d{\\p0}",
        c, alpha or 0,
        cx, cy - r,
        cx + k, cy - r, cx + r, cy - k, cx + r, cy,
        cx + r, cy + k, cx + k, cy + r, cx, cy + r,
        cx - k, cy + r, cx - r, cy + k, cx - r, cy,
        cx - r, cy - k, cx - k, cy - r, cx, cy - r)
end

local function ring(cx, cy, r, c)
    local k = r * 0.5523
    return string.format("{\\an7\\pos(0,0)\\bord2.5\\shad0\\1a&HFF&\\3c%s\\p1}m %d %d b %d %d %d %d %d %d b %d %d %d %d %d %d b %d %d %d %d %d %d b %d %d %d %d %d %d{\\p0}",
        c,
        cx, cy - r,
        cx + k, cy - r, cx + r, cy - k, cx + r, cy,
        cx + r, cy + k, cx + k, cy + r, cx, cy + r,
        cx - k, cy + r, cx - r, cy + k, cx - r, cy,
        cx - r, cy - k, cx - k, cy - r, cx, cy - r)
end

local function name_color(name)
    local h = 5381
    for i = 1, #name do h = (h * 33 + name:byte(i)) % 4294967296 end
    local palette = { col(124, 92, 255), col(232, 96, 140), col(64, 170, 230), col(70, 190, 120), col(240, 160, 60), col(150, 110, 220), col(60, 180, 180) }
    return palette[(h % #palette) + 1]
end

mp.register_script_message("gs-members", function(json)
    local list = utils.parse_json(json or "[]") or {}
    for i = 1, used_overlays do mp.commandv("overlay-remove", tostring(i)) end
    used_overlays = 0
    members = {}
    local y = 16
    for i, m in ipairs(list) do
        if i > MAX_SHOWN then break end
        local size = tonumber(m.size) or 40
        local e = {
            id = m.id, name = m.name or "?", host = m.host == true,
            size = size, x = 16, y = y, color = name_color(m.name or "?"),
            initial = (m.name or "?"):match("[%z\1-\127\194-\244][\128-\191]*") or "?",
        }
        if type(m.file) == "string" then
            e.file = m.file
            used_overlays = used_overlays + 1
            mp.commandv("overlay-add", tostring(used_overlays), tostring(e.x), tostring(e.y), m.file, "0", "bgra",
                tostring(size), tostring(size), tostring(size * 4))
        end
        members[#members + 1] = e
        y = y + size + 8
    end
    extra_members = math.max(0, #list - MAX_SHOWN)
    members_bottom = y
end)

local function render_social()
    local d = dims()
    if not d then return end
    social.res_x, social.res_y = d.w, d.h
    local now = mp.get_time()
    local ass = {}

    -- Status (reconectando) no topo, centralizado.
    if status_text ~= "" then
        -- Janela estreita: desce uma linha para não encostar nas estatísticas (canto direito).
        local sy = px(14)
        if stats ~= "" and (pinned or fade > 0) and (d.w + text_w(status_text, px(14))) / 2 + px(38) > d.w - text_w(stats, px(13)) then
            sy = px(50)
        end
        ass[#ass + 1] = (pill(d.w / 2, sy, status_text, px(14), 0.5, 1))
    end

    -- Quem está na sala: coluna de avatares (passe o mouse para ver o nome).
    for _, m in ipairs(members) do
        local cx, cy, r = m.x + m.size / 2, m.y + m.size / 2, m.size / 2
        if not m.file then
            ass[#ass + 1] = circle(cx, cy, r, m.color, 0)
            ass[#ass + 1] = string.format("{\\an5\\pos(%d,%d)\\fs%d\\fnInter SemiBold\\b0\\bord0\\shad0\\1c%s}%s",
                cx, cy, math.floor(m.size * 0.45), WHITE, esc(m.initial))
        end
        if m.host then
            -- Anel vermelho = transmitindo.
            ass[#ass + 1] = ring(cx, cy, r + 2, T.live)
        end
        if mouse.hover and (mouse.x - cx) ^ 2 + (mouse.y - cy) ^ 2 <= (r + 2) ^ 2 then
            local who = esc(m.name)
            if m.host then who = who .. L("  ·  transmitindo", "  ·  streaming") end
            ass[#ass + 1] = (pill(m.x + m.size + px(10), cy - math.floor(px(13) * 2.1 + 0.5) / 2, who, px(13), 0, 1))
        end
    end
    if extra_members > 0 then
        ass[#ass + 1] = string.format("{\\an7\\pos(%d,%d)\\fs15\\fnInter SemiBold\\b0\\bord2\\shad0\\3c&H000000&\\1c%s}+%d",
            16, members_bottom + 4, WHITE, extra_members)
    end

    -- Chat no canto inferior esquerdo (some depois de alguns segundos; fica visível enquanto digita).
    local y = typing and (d.h - 70) or (d.h - 24)
    -- Janela estreita: a barra de controles chega até o chat; ele sobe para não ficar embaixo dela.
    if bar and bar.x < 420 * S then y = math.min(y, bar.y - px(12) - (react_box and react_box.h or 0)) end
    for i = #chat_lines, 1, -1 do
        local m = chat_lines[i]
        local age = now - m.t
        if typing or age < CHAT_SECS then
            local a = 0
            if not typing and age > CHAT_SECS - 3 then a = math.floor((age - (CHAT_SECS - 3)) / 3 * 255) end
            ass[#ass + 1] = string.format(
                "{\\an1\\pos(%d,%d)\\fs%d\\bord2\\shad1\\b0\\3c&H000000&\\alpha&H%02X&}{\\fn%s\\1c%s}%s:{\\fn%s\\1c%s} %s",
                16, y, px(22), math.min(255, a), F_SEMI, T.accent_video, esc(m.from), F_TXT, WHITE, esc(m.text))
            y = y - px(28)
        end
    end

    -- Reações subindo pelo lado direito.
    local keep = {}
    for _, r in ipairs(reacts) do
        local age = now - r.t
        if age < 3 then
            keep[#keep + 1] = r
            local ry = d.h - 110 - age * 170
            local rx = d.w - 260 + r.x * 160
            local a = age > 2 and math.floor((age - 2) * 255) or 0
            local font = (r.r == "GG") and "\\fnInter SemiBold\\b0\\fs44" or "\\fnSegoe UI Emoji\\fs56"
            ass[#ass + 1] = string.format("{\\an2\\pos(%d,%d)%s\\bord2\\shad1\\3c&H000000&\\1c%s\\alpha&H%02X&}%s",
                rx, ry, font, WHITE, a, esc(r.r))
            ass[#ass + 1] = string.format("{\\an8\\pos(%d,%d)\\fs14\\fnInter SemiBold\\bord1\\shad0\\3c&H000000&\\1c%s\\alpha&H%02X&}%s",
                rx, ry + 4, "&HD0D0D0&", a, esc(r.from))
        end
    end
    reacts = keep

    -- Marcadores de "apontar": anel que abre e some rápido.
    local keep_p = {}
    local vw, vh = d.w - d.ml - d.mr, d.h - d.mt - d.mb
    for _, pg in ipairs(pings) do
        local age = now - pg.t
        if age < PING_SECS then
            keep_p[#keep_p + 1] = pg
            local px, py = d.ml + pg.x * vw, d.mt + pg.y * vh
            local k = age / PING_SECS
            local a = math.floor(k * k * 255)
            local c = name_color(pg.from)
            ass[#ass + 1] = ring(px, py, 8 + k * 26, c):gsub("\\1a&HFF&", "\\1a&HFF&\\3a&H" .. string.format("%02X", a) .. "&", 1)
            ass[#ass + 1] = circle(px, py, 5, c, a)
            ass[#ass + 1] = string.format("{\\an2\\pos(%d,%d)\\fs15\\fnInter SemiBold\\b0\\bord2\\shad0\\3c&H000000&\\1c%s\\alpha&H%02X&}%s",
                px, py - 14, WHITE, a, esc(pg.from))
        end
    end
    pings = keep_p

    -- Traços desenhados (de todo mundo) e o que você está desenhando agora.
    local keep_s = {}
    for _, st in ipairs(strokes) do
        local age = now - st.t
        if age < DRAW_SECS then
            keep_s[#keep_s + 1] = st
            local a = age > DRAW_SECS - 0.8 and math.floor((age - (DRAW_SECS - 0.8)) / 0.8 * 255) or 0
            local pts = {}
            for i, p in ipairs(st.pts) do pts[i] = { d.ml + p[1] * vw, d.mt + p[2] * vh } end
            local c = name_color(st.from)
            ass[#ass + 1] = polyline(pts, "&H000000&", 5, math.min(255, a + 60))
            ass[#ass + 1] = polyline(pts, c, 3, a)
            local last = pts[#pts]
            ass[#ass + 1] = string.format("{\\an1\\pos(%d,%d)\\fs15\\fnInter SemiBold\\b0\\bord2\\shad0\\3c&H000000&\\1c%s\\alpha&H%02X&}%s",
                last[1] + 6, last[2] - 6, WHITE, a, esc(st.from))
        end
    end
    strokes = keep_s
    if drawing then
        -- Amostra a posição do mouse enquanto o botão direito está pressionado.
        local u, v = (mouse.x - d.ml) / vw, (mouse.y - d.mt) / vh
        if u >= 0 and u <= 1 and v >= 0 and v <= 1 then
            local lp = drawing.pts[#drawing.pts]
            if not lp or math.abs((u - lp[1]) * vw) + math.abs((v - lp[2]) * vh) > 6 then
                if #drawing.pts < 64 then drawing.pts[#drawing.pts + 1] = { u, v } end
            end
        end
        if math.abs(mouse.x - drawing.x0) + math.abs(mouse.y - drawing.y0) > 10 then drawing.moved = true end
        if drawing.moved then
            local pts = {}
            for i, p in ipairs(drawing.pts) do pts[i] = { d.ml + p[1] * vw, d.mt + p[2] * vh } end
            ass[#ass + 1] = polyline(pts, T.accent, 3, 0)
        end
    end

    -- Modo privacidade: quem assiste vê "Volto já" no lugar do vídeo; o transmissor, um aviso. A capa
    -- fica atrás do resto: controles e chat continuam aparecendo.
    local cov = ""
    if privacy and mode == "preview" then
        ass[#ass + 1] = (pill(d.w / 2, px(14), L("Modo privacidade ligado: quem assiste vê \"Volto já\" (Ctrl+F9 desliga)",
            "Privacy mode on: viewers see \"Be right back\" (Ctrl+F9 turns it off)"), px(13), 0.5, 1))
    elseif privacy then
        local who = privacy ~= "" and esc(privacy) or L("O transmissor", "The streamer")
        cov = table.concat({
            rrect(0, 0, d.w, d.h, 0, T.bg, 0),
            icon(d.w / 2, d.h / 2 - px(66), "\238\142\158", px(52), T.accent),
            label(d.w / 2, d.h / 2, L("Volto já", "Be right back"), px(40), T.text, 5),
            label(d.w / 2, d.h / 2 + px(42), who .. L(" pausou a imagem por um instante.", " paused the picture for a moment."),
                px(16), T.muted, 5, F_TXT),
        }, "\n")
    end
    if cov ~= cover.data then
        cover.res_x, cover.res_y = d.w, d.h
        cover.data = cov
        cover:update()
    end

    social.data = table.concat(ass, "\n")
    social:update()
end

mp.add_periodic_timer(1 / 30, render_social)

-- Enter: caixa de texto do chat (mpv 0.38+). Esc cancela.
open_chat = function()
    if not input_ok or typing then return end
    typing = true
    input.get({
        prompt = L("Mensagem: ", "Message: "),
        submit = function(t)
            if t and t:match("%S") then mp.commandv("script-message", "gs-out-chat", t) end
            input.terminate()
        end,
        closed = function() typing = false end,
    })
end
mp.add_forced_key_binding("ENTER", "gs_chat", open_chat)

-- Botão direito: clique = aponta; segurar e arrastar = desenha um traço (fora do painel; os pontos
-- são enviados em relação ao vídeo).
mp.add_forced_key_binding("MBTN_RIGHT", "gs_ping", function(e)
    local d = dims()
    if not d then return end
    local vw, vh = d.w - d.ml - d.mr, d.h - d.mt - d.mb
    if vw <= 0 or vh <= 0 then return end
    if e.event == "down" then
        if over_panel(mouse.x, mouse.y) then return end
        local u, v = (mouse.x - d.ml) / vw, (mouse.y - d.mt) / vh
        if u < 0 or u > 1 or v < 0 or v > 1 then return end
        drawing = { pts = { { u, v } }, x0 = mouse.x, y0 = mouse.y, moved = false }
    elseif e.event == "up" and drawing then
        local st = drawing
        drawing = nil
        if st.moved and #st.pts >= 2 then
            local parts = {}
            for i, p in ipairs(st.pts) do parts[i] = string.format("%.4f,%.4f", p[1], p[2]) end
            mp.commandv("script-message", "gs-out-draw", table.concat(parts, ";"))
        else
            local p = st.pts[1]
            mp.commandv("script-message", "gs-out-ping", string.format("%.4f", p[1]), string.format("%.4f", p[2]))
        end
    end
end, { complex = true })
mp.add_forced_key_binding("KP_ENTER", "gs_chat_kp", open_chat)
-- S/Shift+S/Ctrl+S do mpv salvam capturas (mpv-shotNNNN.jpg) na pasta do GameStream sem querer.
for _, k in ipairs({ "s", "S", "Ctrl+s", "Alt+s" }) do
    mp.add_forced_key_binding(k, "gs_noshot_" .. k, function() end)
end
for i, r in ipairs(REACTIONS) do
    mp.add_forced_key_binding(tostring(i), "gs_react_" .. i, function()
        if typing then return end
        react(r)
    end)
end
-- Fechar a janela (X, Alt+F4) ou Q: avisa o GameStream antes de sair. Sem vídeo chegando (o
-- transmissor parou ou a conexão caiu) o mpv fica preso esperando dados e não fecha sozinho; quem
-- fecha então é o GameStream.
for _, k in ipairs({ "CLOSE_WIN", "q", "Q" }) do
    mp.add_forced_key_binding(k, "gs_close_" .. k, function()
        mp.commandv("script-message", "gs-out-close", "1")
        mp.command("quit")
    end)
end
