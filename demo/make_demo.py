#!/usr/bin/env python3
"""Record docs/demo.gif: the real daemon and phone page next to a laptop panel.

Needs a release build, Pillow, Playwright and a Chromium. The clipboard tools are
stand-ins from demo/fakebin and the history is sample data, so nothing from a real
clipboard is used.

    cargo build --release && python3 demo/make_demo.py
"""
import html
import os
import shutil
import socket
import subprocess
import tempfile
import time
from io import BytesIO
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont
from playwright.sync_api import sync_playwright

ROOT = Path(__file__).resolve().parent.parent
BIN = ROOT / "target/release/pasteway"
FAKE = ROOT / "demo/fakebin"
OUT = ROOT / "docs/demo.gif"
PORT = 18445
FONT = "/usr/share/fonts/TTF/JetBrainsMono-ExtraBold.ttf"
BG, LINE, TEXT, MUTED, ACCENT = "#0f1110", "#323936", "#e6ebe8", "#9ba6a0", "#6fe09c"

SAMPLE = [
    "git push -u origin main",
    "https://github.com/example/repo/pull/42",
    "ssh deploy@staging.example.com",
    "cargo build --release && systemctl --user restart pasteway",
    "buy milk",
]

tmp = Path(tempfile.mkdtemp())
env = {**os.environ, "XDG_CONFIG_HOME": str(tmp / "conf"), "PASTEWAY_BIND": "127.0.0.1",
       "PASTEWAY_PORT": str(PORT), "PASTEWAY_DEMO_DIR": str(tmp), "PATH": f"{FAKE}:{os.environ['PATH']}"}
(tmp / "hist").write_text("".join(f"{len(SAMPLE) - i}\t{t}\n" for i, t in enumerate(SAMPLE)))
(tmp / "clip").write_text(SAMPLE[0])
(tmp / "cliptype").write_text("text/plain\n")
(tmp / "run").mkdir(mode=0o700)
(tmp / "report.pdf").write_bytes(b"%PDF-1.4 sample " + b"x" * 90_000)
env["XDG_RUNTIME_DIR"] = str(tmp / "run")  # where `pasteway send` queues files
subprocess.run([BIN, "init"], env=env, check=True, capture_output=True)
token = (tmp / "conf/pasteway/token").read_text().strip()
daemon = subprocess.Popen([BIN, "serve"], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
for _ in range(50):
    try:
        socket.create_connection(("127.0.0.1", PORT), 0.2).close()
        break
    except OSError:
        time.sleep(0.1)


def laptop_html(lines):
    term = "".join(
        f'<div><span class="p">$ </span>{html.escape(t)}</div>' if k == "cmd" else f'<div class="o">{html.escape(t)}</div>'
        for k, t in lines)
    hist = [l.split("\t", 1) for l in (tmp / "hist").read_text().splitlines()][:8]
    menu = "".join(f"<li>{html.escape(t)}</li>" for _, t in hist)
    return f"""<body style="margin:0;background:{BG};color:{TEXT};font:15px/1.55 'JetBrains Mono',monospace">
<style>.w{{margin:0 0 16px;border:1px solid {LINE}}} .b{{padding:6px 12px;border-bottom:1px solid {LINE};color:{MUTED};font-size:13px}}
.t{{padding:10px 12px;height:250px;overflow:hidden}} .p{{color:{ACCENT}}} .o{{color:{MUTED}}}
ul{{list-style:none;margin:0;padding:6px 0;height:380px;overflow:hidden}} li{{padding:3px 12px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}}</style>
<div class="w"><div class="b">terminal</div><div class="t">{term}</div></div>
<div class="w"><div class="b">clipmenu (cliphist history)</div><ul>{menu}</ul></div></body>"""


def compose(left, phone, caption):
    W, H, M, TOP, CAP = 1062, 914, 24, 38, 64
    im = Image.new("RGB", (W, H), BG)
    d = ImageDraw.Draw(im)
    f18, f20 = ImageFont.truetype(FONT, 18), ImageFont.truetype(FONT, 19)
    d.text((M, M), "Laptop", font=f18, fill=ACCENT)
    d.text((M + 600 + M, M), "Phone", font=f18, fill=ACCENT)
    y = M + TOP
    im.paste(left, (M, y))
    im.paste(phone, (M + 600 + M, y))
    d.rectangle([M - 1, y - 1, M + 600, y + 760], outline=LINE)
    d.rectangle([M + 600 + M - 1, y - 1, M + 600 + M + 390, y + 760], outline=LINE)
    w = d.textlength(caption, font=f20)
    d.text(((W - w) / 2, y + 760 + 22), caption, font=f20, fill=TEXT)
    return im


frames, lines = [], [("cmd", "systemctl --user is-active pasteway"), ("out", "active")]
with sync_playwright() as p:
    b = p.chromium.launch(executable_path="/usr/bin/chromium", args=["--no-sandbox"])
    ctx = b.new_context(ignore_https_errors=True, bypass_csp=True, viewport={"width": 390, "height": 760},
                        color_scheme="dark", permissions=["clipboard-read", "clipboard-write"])
    pg = ctx.new_page()
    lp = b.new_page(viewport={"width": 600, "height": 760})

    def laptop_copy(text):
        lines.append(("cmd", f'echo -n "{text}" | wl-copy'))
        subprocess.run([str(FAKE / "wl-copy")], input=text.encode(), env=env, check=True)

    def snap(caption, secs):
        lp.set_content(laptop_html(lines[-9:]))  # the terminal shows its last lines
        lp.wait_for_timeout(150)
        frames.append((compose(Image.open(BytesIO(lp.screenshot())), Image.open(BytesIO(pg.screenshot())), caption), secs))

    pg.goto(f"https://127.0.0.1:{PORT}/#{token}")
    pg.wait_for_function("document.getElementById('conn-text').textContent==='Connected' && document.querySelectorAll('#list li').length===5")
    snap("pasteway runs on the laptop. The phone shows the same history as clipmenu.", 3)

    cmd = "journalctl --user -u pasteway -f"
    laptop_copy(cmd)
    pg.wait_for_function(f"document.getElementById('box').value===`{cmd}` && document.querySelectorAll('#list li').length===6", timeout=10000)
    snap("Copy on the laptop: the phone receives it and copies it to its own clipboard.", 3.5)

    pg.fill("#q", "gh")
    snap("Search the history on the phone. Letters in order, matches highlighted.", 3)
    pg.fill("#q", "")

    link = "https://github.com/example/repo/pull/43"
    laptop_copy(link)
    pg.wait_for_function(f"document.getElementById('box').value==='{link}' && document.querySelectorAll('#list li').length===7", timeout=10000)
    snap("A copied link gets an Open link button.", 3.5)

    pg.evaluate("navigator.clipboard.writeText('meet at 5pm?')")
    pg.click("#paste")
    pg.wait_for_function("document.getElementById('msg').textContent.startsWith('Sent')")
    time.sleep(0.4)
    lines += [("cmd", "wl-paste"), ("out", (tmp / "clip").read_text())]
    snap("Paste & send on the phone: the text lands in the laptop clipboard.", 3.5)

    lines.append(("cmd", "pasteway send report.pdf"))
    out = subprocess.run([str(BIN), "send", "report.pdf"], cwd=tmp, env=env, check=True, capture_output=True, text=True).stdout.strip()
    lines.append(("out", out))
    pg.wait_for_function("document.querySelectorAll('#files li').length===1", timeout=10000)
    snap("pasteway send queues a file. It shows up on the phone at once, ready to download.", 3.5)

    png = Image.new("RGB", (64, 64), (111, 224, 156))
    buf = BytesIO()
    png.save(buf, "PNG")
    import base64
    pg.evaluate("""async b64 => { const bin = atob(b64); const u = new Uint8Array(bin.length);
      for (let i = 0; i < bin.length; i++) u[i] = bin.charCodeAt(i);
      await navigator.clipboard.write([new ClipboardItem({'image/png': new Blob([u], {type: 'image/png'})})]); }""",
                base64.b64encode(buf.getvalue()).decode())
    pg.click("#paste")
    pg.wait_for_function("document.getElementById('msg').textContent.startsWith('Sent image')")
    time.sleep(0.4)
    lines += [("cmd", "wl-paste --list-types"), ("out", (tmp / "cliptype").read_text().strip())]
    snap("Paste & send also sends an image. The laptop clipboard gets it and clipmenu keeps it.", 4)
    b.close()

daemon.terminate()
shutil.rmtree(tmp, ignore_errors=True)

pal = [f.convert("RGB").quantize(colors=64, method=Image.Quantize.MEDIANCUT, dither=Image.Dither.NONE) for f, _ in frames]
pal[0].save(OUT, save_all=True, append_images=pal[1:], duration=[int(s * 1000) for _, s in frames], loop=0, optimize=True, disposal=2)
print(f"wrote {OUT} ({OUT.stat().st_size // 1024} KB, {len(frames)} frames)")
