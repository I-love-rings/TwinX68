# ソフトウェアキーボードの絵を描く（写真は使わない）。位置は src/front/softkbd_keys.rs の表から読む。
#   python tools/softkbd.py     → src/front/softkbd.png（字は Windows の BIZ UDゴシック）
import re, sys, os
from PIL import Image, ImageDraw, ImageFont
root = sys.argv[1] if len(sys.argv) > 1 else os.path.join(os.path.dirname(os.path.abspath(__file__)), '..')
front = os.path.join(root, 'src', 'front')
keys = [(int(a, 16), *map(float, b.split(','))) for a, b in re.findall(r'\(0x(\w\w), ([\d., ]+)\),', open(os.path.join(front, 'softkbd_keys.rs'), encoding='utf-8').read())]
S = 4; W, H = 1003, 330
fd = os.path.join(os.environ['WINDIR'], 'Fonts')
F = lambda n, b=False: ImageFont.truetype(os.path.join(fd, 'BIZ-UDGothicB.ttc' if b else 'BIZ-UDGothicR.ttc'), int(n * S))
name = {0x61: 'BREAK', 0x62: 'COPY', 0x5A: 'かな', 0x5B: 'ローマ字', 0x5C: 'コード\n入力', 0x5D: 'CAPS', 0x52: '記号\n入力', 0x53: '登録', 0x54: 'HELP', 0x01: 'ESC', 0x0F: 'BS', 0x10: 'TAB',
        0x71: 'CTRL', 0x70: 'SHIFT', 0x5F: 'ひらがな', 0x55: 'XF1', 0x56: 'XF2', 0x57: 'XF3', 0x58: 'XF4', 0x59: 'XF5', 0x60: '全角', 0x36: 'HOME', 0x5E: 'INS', 0x37: 'DEL', 0x38: 'ROLL\nUP', 0x39: 'ROLL\nDOWN',
        0x3A: 'UNDO', 0x72: 'OPT.1', 0x73: 'OPT.2', 0x3F: 'CLR', 0x4E: 'ENTER', 0x35: '', 0x1D: ''}
name.update({0x63 + i: f'F{i + 1}' for i in range(10)})
name.update(dict(zip(range(0x40, 0x52), '/*-789+456=123')) | {0x4F: '0', 0x50: ',', 0x51: '.'})
# 主キー：(左上, 左下, 右上のかな, 右下のかな)
main = dict(zip(range(0x02, 0x0F), [('!', '1', '', 'ぬ'), ('"', '2', '', 'ふ'), ('#', '3', 'ぁ', 'あ'), ('$', '4', 'ぅ', 'う'), ('%', '5', 'ぇ', 'え'), ('&', '6', 'ぉ', 'お'), ("'", '7', 'ゃ', 'や'), ('(', '8', 'ゅ', 'ゆ'), (')', '9', 'ょ', 'よ'), ('', '0', 'を', 'わ'), ('=', '-', '', 'ほ'), ('~', '^', '', 'へ'), ('|', '¥', '', 'ー')]))
for a, ks, kn in ((0x11, 'QWERTYUIOP', 'たていすかんなにらせ'), (0x1E, 'ASDFGHJKL', 'ちとしはきくまのり'), (0x2A, 'ZXCVBNM', 'つさそひこみも')):
    for i, (k, n) in enumerate(zip(ks, kn)): main[a + i] = (k, '', {'E': 'ぃ', 'Z': 'っ'}.get(k, ''), n)
main.update({0x1B: ('`', '@', '', '゛'), 0x1C: ('{', '[', '「', '゜'), 0x27: ('+', ';', '', 'れ'), 0x28: ('*', ':', '', 'け'), 0x29: ('}', ']', '」', 'む'),
             0x31: ('<', ',', '、', 'ね'), 0x32: ('>', '.', '。', 'る'), 0x33: ('?', '/', '・', 'め'), 0x34: ('_', '', '', 'ろ')})
im = Image.new('RGBA', (W * S, H * S)); d = ImageDraw.Draw(im); R = lambda x, y, w, h: [int(x * S), int(y * S), int((x + w) * S) - 1, int((y + h) * S) - 1]
d.rounded_rectangle(R(0, 0, W, H), 14 * S, (24, 25, 29)); d.rounded_rectangle(R(1, 1, W - 2, H - 4), 13 * S, (52, 54, 61))
for a in ((14, 42, 652, 50), (674, 42, 135, 50), (812, 42, 178, 50), (14, 102, 652, 213), (674, 102, 135, 213), (812, 102, 178, 213)): d.rounded_rectangle(R(*a), 5 * S, (29, 30, 35))
TX = (226, 228, 234)
def text(cx, cy, t, n, b=False):
    ls = t.split('\n'); f = F(n, b); lh = n * 1.12
    for i, l in enumerate(ls): d.text((cx * S, (cy + (i - (len(ls) - 1) / 2) * lh) * S), l, TX, f, 'mm')
for c, x, y, w, h in keys:
    x += 1; y += 1; w -= 2; h -= 2
    d.rounded_rectangle(R(x, y, w, h), 4 * S, (13, 14, 17)); d.rounded_rectangle(R(x + .7, y + .7, w - 1.4, h - 2.2), 3.6 * S, (47, 49, 56))
    tx, ty, tw, th = x + 3, y + 1.8, w - 6, h - 7; d.rounded_rectangle(R(tx, ty, tw, th), 3 * S, (66, 69, 78)); d.rounded_rectangle(R(tx + .6, ty + .9, tw - 1.2, th - 1.3), 2.6 * S, (57, 60, 68))
    mx, my = tx + tw / 2, ty + th / 2
    if c in main:
        a, b, k, l = main[c]
        if b or not a.isalpha():
            text(tx + 9, ty + 7, a, 9.5); text(tx + 9, ty + 18, b, 9.5)
        else: text(tx + 9.5, ty + 8, a, 12)
        text(tx + 23, ty + 7, k, 8.5); text(tx + 23, ty + 18, l, 9.5)
    elif 0x3B <= c <= 0x3E:
        q = {0x3B: (-1, 0), 0x3D: (1, 0), 0x3C: (0, -1), 0x3E: (0, 1)}[c]; p = [(8, 0), (0, -7), (0, -2.5), (-8, -2.5), (-8, 2.5), (0, 2.5), (0, 7)]
        d.polygon([((mx + u * q[0] - v * q[1]) * S, (my + u * q[1] + v * q[0]) * S) for u, v in p], outline=TX, width=S)
    elif c == 0x1D:
        d.line([(int(a * S), int(b * S)) for a, b in ((mx + 9, my - 15), (mx + 9, my + 9), (mx - 6, my + 9))], TX, S + 2, 'curve'); d.polygon([(int(a * S), int(b * S)) for a, b in ((mx - 13, my + 9), (mx - 5, my + 4), (mx - 5, my + 14))], TX)
    else:
        t = name[c]; lead = max(t.split('\n'), key=len) if t else ''; wide = any(ord(z) > 255 for z in t)
        n = 15 if 0x40 <= c <= 0x51 and c != 0x4E else (8 if '\n' in t else 9.5)
        while lead and F(n).getlength(lead) > (tw - 2) * S: n -= .25
        if c in (0x5A, 0x5B, 0x5C, 0x5D, 0x5E, 0x5F, 0x60): n = min(n, 7) if '\n' in t else n; my -= 4.5 if '\n' in t else 4   # 下にランプが点くキー
        text(mx, my, t, n)
im = im.convert('RGBa').resize((W, H), Image.LANCZOS).convert('RGBA'); im.save(os.path.join(front, 'softkbd.png'), optimize=True)
