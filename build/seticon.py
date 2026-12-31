# exe にアイコン（エクスプローラーに出るもの）を入れる。
#   python build\seticon.py <exe> <PNG（正方形）か、大きさごとの PNG を入れたフォルダ（build\icon）>
# リソースコンパイラが要らないよう、Windows の UpdateResource で exe に直接書き込む。
import sys, os, io, struct, time, ctypes
from ctypes import wintypes
from PIL import Image

exe, png = sys.argv[1], sys.argv[2]
images = []
if os.path.isdir(png):      # フォルダ：大きさごとに別の絵（256.png、128.png …）
    for n in (256, 128, 64, 48, 32, 24, 16):
        im = Image.open(os.path.join(png, f'{n}.png')).convert('RGBA'); assert im.size == (n, n), (n, im.size)
        b = io.BytesIO(); im.save(b, 'PNG'); images.append((n, b.getvalue()))
else:
    src = Image.open(png).convert('RGBA')
    for n in (256, 64, 48, 32, 24, 16):
        b = io.BytesIO(); src.resize((n, n), Image.LANCZOS).save(b, 'PNG'); images.append((n, b.getvalue()))
# アイコンの束（RT_GROUP_ICON）：見出しのあとに、1 枚ごとの大きさとリソース番号
grp = struct.pack('<HHH', 0, 1, len(images))
for i, (n, d) in enumerate(images):
    grp += struct.pack('<BBBBHHIH', n & 255, n & 255, 0, 0, 1, 32, len(d), i + 1)
k = ctypes.WinDLL('kernel32', use_last_error=True)
k.BeginUpdateResourceW.restype = wintypes.HANDLE
k.BeginUpdateResourceW.argtypes = [wintypes.LPCWSTR, wintypes.BOOL]
k.UpdateResourceW.argtypes = [wintypes.HANDLE, ctypes.c_void_p, ctypes.c_void_p, wintypes.WORD, ctypes.c_char_p, wintypes.DWORD]
k.EndUpdateResourceW.argtypes = [wintypes.HANDLE, wintypes.BOOL]
def put():
    h = k.BeginUpdateResourceW(exe, False)
    if not h: return False
    ok = True
    for i, (n, d) in enumerate(images):
        ok &= bool(k.UpdateResourceW(h, 3, i + 1, 0x0409, d, len(d)))       # RT_ICON
    ok &= bool(k.UpdateResourceW(h, 14, 1, 0x0409, grp, len(grp)))            # RT_GROUP_ICON
    return bool(k.EndUpdateResourceW(h, not ok)) and ok
# 作ったばかりの exe は、ウイルス対策ソフトなどが調べているあいだ書き込めないことがあるので、少し待ってやり直す
for t in range(20):
    if put(): break
    e = ctypes.get_last_error(); time.sleep(1)
else: raise ctypes.WinError(e)
print('アイコンを入れた', exe)
