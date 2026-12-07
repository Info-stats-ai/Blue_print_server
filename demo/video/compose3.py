"""compose3.py <take dir> <voice dir> <scenes.json> <out.mp4>
Builds the demo video: for each scene, one or two views (a part of Alice's
or Bob's recorded window, a still picture, or a title card), a caption, and
that scene's narration. A scene lasts as long as its narration plus a pause.
"""
import bisect, json, os, subprocess, sys, wave
from PIL import Image, ImageDraw, ImageFont

take, voice, scenes_file, out = sys.argv[1:5]
SCENES = json.load(open(scenes_file))
FPS, W, H = 20, 1920, 1080
BG = (9, 11, 14)
INK, SOFT, ACCENT = (238, 240, 243), (140, 148, 160), (94, 234, 212)
TOP, BAND, SIDE, GAP = 64, 170, 28, 22          # label row, caption band, margins
font = lambda size, index=0: ImageFont.truetype("/System/Library/Fonts/HelveticaNeue.ttc", size, index=index)
F_LABEL, F_NOTE, F_CAP, F_TITLE, F_SUB = font(28, 1), font(22), font(40), font(76, 1), font(40)
WHO = {"a": ("Alice", (167, 139, 250)), "b": ("Bob", (190, 220, 110))}


def wav_seconds(path):
    with wave.open(path) as w:
        return w.getnframes() / w.getframerate()


frames = {}
for side in "ab":
    names = sorted(n for n in os.listdir(f"{take}/{side}") if n.endswith(".jpg"))
    frames[side] = ([int(n[:-4]) / 1000 for n in names], names)

cache = {}


def view_image(view, p, box_w, box_h):
    """One view, scaled to fit the box. p is how far through the scene we are."""
    kind = view["src"]
    if kind == "img":
        key = ("img", view["path"], box_w, box_h)
        if key not in cache:
            im = Image.open(view["path"]).convert("RGB")
            scale = min(box_w / im.width, box_h / im.height)
            cache[key] = im.resize((round(im.width * scale), round(im.height * scale)), Image.LANCZOS)
        return cache[key]
    times, names = frames[kind]
    t = view["t0"] + (view["t1"] - view["t0"]) * p
    i = max(0, bisect.bisect_right(times, t) - 1)
    crop = tuple(view.get("crop") or (0, 0, 1, 1))
    key = (kind, i, crop, box_w, box_h)
    if key not in cache:
        if len(cache) > 40:
            for old in [k for k in cache if k[0] != "img"][:20]:
                del cache[old]
        im = Image.open(f"{take}/{kind}/{names[i]}").convert("RGB")
        x0, y0, x1, y1 = crop
        im = im.crop((round(x0 * im.width), round(y0 * im.height), round(x1 * im.width), round(y1 * im.height)))
        scale = min(box_w / im.width, box_h / im.height)
        cache[key] = im.resize((round(im.width * scale), round(im.height * scale)), Image.LANCZOS)
    return cache[key]


def rounded(im, radius=14):
    mask = Image.new("L", im.size, 0)
    ImageDraw.Draw(mask).rounded_rectangle((0, 0, im.width - 1, im.height - 1), radius, fill=255)
    return mask


def draw_scene(scene, p):
    im = Image.new("RGB", (W, H), BG)
    d = ImageDraw.Draw(im)
    if "title" in scene:
        lines = scene["title"]
        y = H / 2 - (len(lines) * 96) / 2 - 20
        for n, line in enumerate(lines):
            f = F_TITLE if n == 0 else F_SUB
            colour = INK if n == 0 else (ACCENT if scene.get("accent") else SOFT)
            w = d.textlength(line, font=f)
            d.text(((W - w) / 2, y), line, font=f, fill=colour)
            y += 110 if n == 0 else 58
        return im
    views = scene["views"]
    box_w = (W - 2 * SIDE - GAP * (len(views) - 1)) // len(views)
    box_h = H - TOP - BAND
    x = SIDE
    for view in views:
        shot = view_image(view, p, box_w, box_h)
        px, py = x + (box_w - shot.width) // 2, TOP + (box_h - shot.height) // 2
        im.paste(shot, (px, py), rounded(shot))
        d.rounded_rectangle((px - 1, py - 1, px + shot.width, py + shot.height), 14, outline=(46, 52, 60), width=2)
        label = view.get("label") or (WHO[view["src"]][0] if view["src"] in WHO else "")
        if label:
            colour = WHO[view["src"]][1] if view["src"] in WHO else ACCENT
            d.ellipse((px + 4, 24, px + 22, 42), fill=colour)
            d.text((px + 34, 15), label, font=F_LABEL, fill=INK)
            note = view.get("note")
            if note:
                d.text((px + 34 + d.textlength(label, font=F_LABEL) + 14, 21), note, font=F_NOTE, fill=SOFT)
        x += box_w + GAP
    d.text((W - SIDE - d.textlength("i-ide.dev", font=F_NOTE), 21), "i-ide.dev", font=F_NOTE, fill=SOFT)
    lines = scene.get("caption", "").split("\n")
    y = H - BAND + (BAND - len(lines) * 52) / 2 - 4
    for line in lines:
        w = d.textlength(line, font=F_CAP)
        d.text(((W - w) / 2, y), line, font=F_CAP, fill=INK)
        y += 52
    return im


# How long each scene lasts, and where its narration starts.
starts, t = [], 0.0
for scene in SCENES:
    spoken = wav_seconds(f"{voice}/{scene['voice']}.wav") if scene.get("voice") else 0
    scene["dur"] = max(scene.get("min", 0), spoken + scene.get("pad", 0.9) + 0.4)
    starts.append(t)
    t += scene["dur"]
total = t

audio_inputs, filters, mixed = [], [], []
for k, scene in enumerate(SCENES):
    if not scene.get("voice"):
        continue
    audio_inputs += ["-i", f"{voice}/{scene['voice']}.wav"]
    n = len(mixed) + 1
    filters.append(f"[{n}:a]adelay={int((starts[k] + 0.4) * 1000)}:all=1[a{n}]")
    mixed.append(f"[a{n}]")
mix = "".join(mixed) + f"amix=inputs={len(mixed)}:normalize=0,apad=whole_dur={total}[aout]"
cmd = ["ffmpeg", "-y", "-loglevel", "error", "-f", "rawvideo", "-pix_fmt", "rgb24", "-s", f"{W}x{H}", "-r", str(FPS), "-i", "-",
       *audio_inputs, "-filter_complex", ";".join(filters) + ";" + mix, "-map", "0:v", "-map", "[aout]",
       "-c:v", "libx264", "-preset", "medium", "-crf", "20", "-pix_fmt", "yuv420p", "-r", "30",
       "-c:a", "aac", "-b:a", "160k", "-ar", "44100", "-ac", "2", "-t", str(total), "-movflags", "+faststart", out]
proc = subprocess.Popen(cmd, stdin=subprocess.PIPE)

FADE = 0.35
prev = None
for f in range(int(total * FPS)):
    t = f / FPS
    k = max(i for i, s in enumerate(starts) if s <= t)
    scene = SCENES[k]
    local = t - starts[k]
    im = draw_scene(scene, min(1.0, local / scene["dur"]))
    # a short dip to dark at each cut, and at both ends
    edge = min(local, scene["dur"] - local, total - t)
    if edge < FADE:
        im = Image.blend(Image.new("RGB", (W, H), BG), im, max(0.0, edge / FADE))
    proc.stdin.write(im.tobytes())
proc.stdin.close()
print("ffmpeg exit", proc.wait(), "length", round(total, 1), "s;", " ".join(f"{k + 1}:{round(s['dur'], 1)}" for k, s in enumerate(SCENES)))
