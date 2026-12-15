#!/usr/bin/env python3
"""Minimal ISO/IEC 18004 QR Code generator (Byte mode, ECC Level L, Versions 1-15).

Zero external dependencies (Python 3.8+ standard library only).
Outputs boolean module matrix, crisp SVG markup, standalone HTML page, and Unicode terminal art.
"""

from __future__ import annotations

import html
from typing import List, Sequence, Tuple

# ECC Level L block specifications for versions 1..15:
# (ec_cw_per_block, group1_blocks, group1_data_cw, group2_blocks, group2_data_cw)
_VERSION_SPEC_L = {
    1: (7, 1, 19, 0, 0),
    2: (10, 1, 34, 0, 0),
    3: (15, 1, 55, 0, 0),
    4: (20, 1, 80, 0, 0),
    5: (26, 1, 108, 0, 0),
    6: (18, 2, 68, 0, 0),
    7: (20, 2, 78, 0, 0),
    8: (24, 2, 97, 0, 0),
    9: (30, 2, 116, 0, 0),
    10: (18, 2, 68, 2, 69),
    11: (20, 4, 81, 0, 0),
    12: (24, 2, 92, 2, 93),
    13: (26, 4, 107, 0, 0),
    14: (30, 3, 115, 1, 116),
    15: (22, 5, 87, 1, 88),
}

_ALIGNMENT_CENTERS = {
    1: (),
    2: (6, 18),
    3: (6, 22),
    4: (6, 26),
    5: (6, 30),
    6: (6, 34),
    7: (6, 22, 38),
    8: (6, 24, 42),
    9: (6, 26, 46),
    10: (6, 28, 50),
    11: (6, 30, 54),
    12: (6, 32, 58),
    13: (6, 34, 62),
    14: (6, 26, 46, 66),
    15: (6, 26, 48, 70),
}

# GF(256) tables with primitive polynomial x^8 + x^4 + x^3 + x^2 + 1 (0x11D)
_GF_EXP = [0] * 512
_GF_LOG = [0] * 256
_x = 1
for _i in range(255):
    _GF_EXP[_i] = _x
    _GF_LOG[_x] = _i
    _x <<= 1
    if _x & 0x100:
        _x ^= 0x11D
for _i in range(255, 512):
    _GF_EXP[_i] = _GF_EXP[_i - 255]


def _gf_mul(a: int, b: int) -> int:
    if a == 0 or b == 0:
        return 0
    return _GF_EXP[_GF_LOG[a] + _GF_LOG[b]]


def _rs_generator_poly(degree: int) -> List[int]:
    poly = [1]
    for i in range(degree):
        factor = [1, _GF_EXP[i]]
        nxt = [0] * (len(poly) + 1)
        for j, a in enumerate(poly):
            nxt[j] ^= _gf_mul(a, factor[0])
            nxt[j + 1] ^= _gf_mul(a, factor[1])
        poly = nxt
    return poly


def _rs_remainder(data: Sequence[int], ec_count: int) -> List[int]:
    gen = _rs_generator_poly(ec_count)
    rem = [0] * ec_count
    for byte in data:
        factor = byte ^ rem[0]
        rem = rem[1:] + [0]
        if factor != 0:
            for i in range(ec_count):
                rem[i] ^= _gf_mul(gen[i + 1], factor)
    return rem


def _format_bits_l(mask_id: int) -> int:
    # ECC Level L indicator = 0b01
    data = (0b01 << 3) | (mask_id & 0x07)
    rem = data << 10
    for shift in range(4, -1, -1):
        if rem & (1 << (shift + 10)):
            rem ^= 0x537 << shift
    return ((data << 10) | rem) ^ 0x5412


def _version_bits(version: int) -> int:
    rem = version << 12
    for shift in range(5, -1, -1):
        if rem & (1 << (shift + 12)):
            rem ^= 0x1F25 << shift
    return (version << 12) | rem


def _select_version(data_len: int) -> int:
    for version in range(1, 16):
        _, g1_cnt, g1_dcw, g2_cnt, g2_dcw = _VERSION_SPEC_L[version]
        total_data_cw = g1_cnt * g1_dcw + g2_cnt * g2_dcw
        count_bits = 8 if version <= 9 else 16
        # 4-bit mode indicator + count_bits + data_len*8 <= total_data_cw*8
        if 4 + count_bits + data_len * 8 <= total_data_cw * 8:
            return version
    raise ValueError("二维码内容过长（超出 Version 15 容量）")


def _encode_codewords(payload: bytes, version: int) -> List[int]:
    ec_cw, g1_cnt, g1_dcw, g2_cnt, g2_dcw = _VERSION_SPEC_L[version]
    total_data_cw = g1_cnt * g1_dcw + g2_cnt * g2_dcw

    bits: List[int] = []

    def append_bits(val: int, length: int) -> None:
        for shift in range(length - 1, -1, -1):
            bits.append((val >> shift) & 1)

    # Mode indicator: Byte mode (0100)
    append_bits(0b0100, 4)
    append_bits(len(payload), 8 if version <= 9 else 16)
    for b in payload:
        append_bits(b, 8)

    capacity_bits = total_data_cw * 8
    # Terminator (up to 4 zero bits)
    term_len = min(4, capacity_bits - len(bits))
    append_bits(0, term_len)
    # Pad to byte boundary
    while len(bits) % 8 != 0:
        bits.append(0)

    data_cw: List[int] = []
    for i in range(0, len(bits), 8):
        byte = 0
        for b in bits[i : i + 8]:
            byte = (byte << 1) | b
        data_cw.append(byte)

    pad_bytes = (0xEC, 0x11)
    pad_idx = 0
    while len(data_cw) < total_data_cw:
        data_cw.append(pad_bytes[pad_idx & 1])
        pad_idx += 1

    # Split into blocks and compute RS ECC
    data_blocks: List[List[int]] = []
    ec_blocks: List[List[int]] = []
    offset = 0
    for _ in range(g1_cnt):
        block = data_cw[offset : offset + g1_dcw]
        offset += g1_dcw
        data_blocks.append(block)
        ec_blocks.append(_rs_remainder(block, ec_cw))
    for _ in range(g2_cnt):
        block = data_cw[offset : offset + g2_dcw]
        offset += g2_dcw
        data_blocks.append(block)
        ec_blocks.append(_rs_remainder(block, ec_cw))

    # Interleave data codewords, then EC codewords
    interleaved: List[int] = []
    max_data_len = max(len(b) for b in data_blocks)
    for i in range(max_data_len):
        for block in data_blocks:
            if i < len(block):
                interleaved.append(block[i])
    for i in range(ec_cw):
        for block in ec_blocks:
            interleaved.append(block[i])
    return interleaved


def _build_base_matrix(version: int) -> Tuple[List[List[bool]], List[List[bool]]]:
    size = 17 + 4 * version
    modules = [[False] * size for _ in range(size)]
    is_func = [[False] * size for _ in range(size)]

    def set_func(r: int, c: int, dark: bool) -> None:
        if 0 <= r < size and 0 <= c < size:
            modules[r][c] = dark
            is_func[r][c] = True

    def draw_finder(top: int, left: int) -> None:
        for dr in range(-1, 8):
            for dc in range(-1, 8):
                r, c = top + dr, left + dc
                if 0 <= r < size and 0 <= c < size:
                    in_outer = 0 <= dr <= 6 and 0 <= dc <= 6
                    on_border = dr in (0, 6) or dc in (0, 6)
                    in_center = 2 <= dr <= 4 and 2 <= dc <= 4
                    dark = in_outer and (on_border or in_center)
                    set_func(r, c, dark)

    draw_finder(0, 0)
    draw_finder(0, size - 7)
    draw_finder(size - 7, 0)

    # Timing patterns
    for i in range(8, size - 8):
        dark = (i % 2) == 0
        set_func(6, i, dark)
        set_func(i, 6, dark)

    # Alignment patterns
    centers = _ALIGNMENT_CENTERS[version]
    for r_c in centers:
        for c_c in centers:
            # Skip positions overlapping the 3 finder patterns
            if (r_c == 6 and c_c == 6) or (r_c == 6 and c_c == centers[-1]) or (r_c == centers[-1] and c_c == 6):
                continue
            for dr in range(-2, 3):
                for dc in range(-2, 3):
                    dark = max(abs(dr), abs(dc)) != 1
                    set_func(r_c + dr, c_c + dc, dark)

    # Reserve format info regions + dark module
    for i in range(9):
        if i != 6:
            set_func(8, i, False)
            set_func(i, 8, False)
    for i in range(8):
        set_func(8, size - 1 - i, False)
    for i in range(7):
        set_func(size - 1 - i, 8, False)
    set_func(size - 8, 8, True)  # Dark module

    # Version information (Versions 7+)
    if version >= 7:
        vbits = _version_bits(version)
        for i in range(18):
            dark = bool((vbits >> i) & 1)
            a = size - 11 + (i % 3)
            b = i // 3
            set_func(a, b, dark)
            set_func(b, a, dark)

    return modules, is_func


def _place_codewords(
    modules: List[List[bool]],
    is_func: List[List[bool]],
    codewords: Sequence[int],
) -> None:
    size = len(modules)
    bit_idx = 0
    total_bits = len(codewords) * 8

    right = size - 1
    upward = True
    while right >= 1:
        if right == 6:
            right -= 1
        rows = range(size - 1, -1, -1) if upward else range(size)
        for r in rows:
            for c in (right, right - 1):
                if not is_func[r][c]:
                    dark = False
                    if bit_idx < total_bits:
                        cw = codewords[bit_idx >> 3]
                        dark = bool((cw >> (7 - (bit_idx & 7))) & 1)
                        bit_idx += 1
                    modules[r][c] = dark
        upward = not upward
        right -= 2


def _mask_condition(mask_id: int, r: int, c: int) -> bool:
    if mask_id == 0:
        return (r + c) % 2 == 0
    if mask_id == 1:
        return r % 2 == 0
    if mask_id == 2:
        return c % 3 == 0
    if mask_id == 3:
        return (r + c) % 3 == 0
    if mask_id == 4:
        return ((r // 2) + (c // 3)) % 2 == 0
    if mask_id == 5:
        return ((r * c) % 2) + ((r * c) % 3) == 0
    if mask_id == 6:
        return (((r * c) % 2) + ((r * c) % 3)) % 2 == 0
    return (((r + c) % 2) + ((r * c) % 3)) % 2 == 0


def _apply_format_info(modules: List[List[bool]], mask_id: int) -> None:
    size = len(modules)
    fbits = _format_bits_l(mask_id)

    def bit(pos: int) -> bool:
        return bool((fbits >> pos) & 1)

    # Copy 1 around top-left finder (bit 14 -> bit 0)
    coords_1 = [
        (8, 0), (8, 1), (8, 2), (8, 3), (8, 4), (8, 5),
        (8, 7), (8, 8), (7, 8),
        (5, 8), (4, 8), (3, 8), (2, 8), (1, 8), (0, 8),
    ]
    for idx, (r, c) in enumerate(coords_1):
        modules[r][c] = bit(14 - idx)

    # Copy 2 bottom-left (bits 14..8) & top-right (bits 7..0)
    for i in range(7):
        modules[size - 1 - i][8] = bit(14 - i)
    for i in range(8):
        modules[8][size - 8 + i] = bit(7 - i)


def _penalty_score(modules: List[List[bool]]) -> int:
    size = len(modules)
    score = 0

    # Rule 1: runs of 5+ same-colored modules in rows & cols
    for r in range(size):
        run_color = modules[r][0]
        run_len = 1
        for c in range(1, size):
            if modules[r][c] == run_color:
                run_len += 1
            else:
                if run_len >= 5:
                    score += 3 + (run_len - 5)
                run_color = modules[r][c]
                run_len = 1
        if run_len >= 5:
            score += 3 + (run_len - 5)

    for c in range(size):
        run_color = modules[0][c]
        run_len = 1
        for r in range(1, size):
            if modules[r][c] == run_color:
                run_len += 1
            else:
                if run_len >= 5:
                    score += 3 + (run_len - 5)
                run_color = modules[r][c]
                run_len = 1
        if run_len >= 5:
            score += 3 + (run_len - 5)

    # Rule 2: 2x2 blocks of same color
    for r in range(size - 1):
        row0 = modules[r]
        row1 = modules[r + 1]
        for c in range(size - 1):
            color = row0[c]
            if color == row0[c + 1] == row1[c] == row1[c + 1]:
                score += 3

    # Rule 3: finder-like patterns 1:1:3:1:1 with 4 light modules on either side
    p1 = (True, False, True, True, True, False, True, False, False, False, False)
    p2 = (False, False, False, False, True, False, True, True, True, False, True)
    for r in range(size):
        row = modules[r]
        for c in range(size - 10):
            seg = tuple(row[c : c + 11])
            if seg == p1 or seg == p2:
                score += 40
    for c in range(size):
        col = [modules[r][c] for r in range(size)]
        for r in range(size - 10):
            seg = tuple(col[r : r + 11])
            if seg == p1 or seg == p2:
                score += 40

    # Rule 4: dark module balance
    dark_count = sum(1 for row in modules for cell in row if cell)
    total = size * size
    k = abs(dark_count * 20 - total * 10) // total
    score += k * 10
    return score


def encode_qr(text: str) -> List[List[bool]]:
    payload = text.encode("utf-8")
    if not payload:
        raise ValueError("二维码内容不能为空")
    version = _select_version(len(payload))
    codewords = _encode_codewords(payload, version)
    base_modules, is_func = _build_base_matrix(version)
    _place_codewords(base_modules, is_func, codewords)

    size = len(base_modules)
    best_matrix: List[List[bool]] = base_modules
    best_score = 1 << 30
    for mask_id in range(8):
        cand = [
            [
                (not base_modules[r][c]) if (not is_func[r][c] and _mask_condition(mask_id, r, c)) else base_modules[r][c]
                for c in range(size)
            ]
            for r in range(size)
        ]
        _apply_format_info(cand, mask_id)
        sc = _penalty_score(cand)
        if sc < best_score:
            best_score = sc
            best_matrix = cand
    return best_matrix


def render_svg(matrix: Sequence[Sequence[bool]], *, border: int = 4, module_px: int = 8) -> str:
    size = len(matrix)
    dim = (size + 2 * border) * module_px
    rects: List[str] = []
    for r, row in enumerate(matrix):
        y = (r + border) * module_px
        c = 0
        while c < size:
            if row[c]:
                start = c
                while c < size and row[c]:
                    c += 1
                x = (start + border) * module_px
                w = (c - start) * module_px
                rects.append(f'<rect x="{x}" y="{y}" width="{w}" height="{module_px}"/>')
            else:
                c += 1
    body = "".join(rects)
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {dim} {dim}" '
        f'width="{dim}" height="{dim}" shape-rendering="crispEdges">'
        f'<rect width="100%" height="100%" fill="#ffffff"/>'
        f'<g fill="#000000">{body}</g></svg>'
    )


def render_html_page(matrix: Sequence[Sequence[bool]], *, title: str = "微信 ClawBot 扫码授权") -> str:
    svg = render_svg(matrix, border=4, module_px=8)
    safe_title = html.escape(title)
    return f"""<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{safe_title}</title>
<style>
  body {{
    font-family: "Microsoft YaHei", -apple-system, BlinkMacSystemFont, sans-serif;
    background: #f5f7fa;
    color: #1f2329;
    margin: 0;
    min-height: 100vh;
    display: flex;
    align-items: center;
    justify-content: center;
  }}
  .card {{
    background: #ffffff;
    border-radius: 16px;
    box-shadow: 0 8px 32px rgba(0, 0, 0, 0.08);
    padding: 32px 36px;
    max-width: 420px;
    text-align: center;
  }}
  h1 {{ font-size: 20px; margin: 0 0 8px; }}
  p {{ font-size: 14px; color: #5c6470; line-height: 1.6; margin: 8px 0; }}
  .qr {{ margin: 20px auto; display: inline-block; padding: 12px; border: 1px solid #e5e7eb; border-radius: 12px; background: #fff; }}
  .qr svg {{ display: block; max-width: 280px; height: auto; }}
  .steps {{ text-align: left; background: #f8fafc; border-radius: 10px; padding: 12px 16px; font-size: 13px; color: #374151; margin-top: 16px; }}
  .steps li {{ margin: 6px 0; }}
  code {{ background: #e8f0fe; color: #1a56db; padding: 1px 6px; border-radius: 4px; }}
</style>
</head>
<body>
  <div class="card">
    <h1>{safe_title}</h1>
    <p>请使用手机微信扫描下方二维码并确认授权</p>
    <div class="qr">{svg}</div>
    <ol class="steps">
      <li>微信扫码并在手机上点击确认（如弹出数字验证码，请告诉 AI 提交验证码）。</li>
      <li>授权成功后，在微信 <b>ClawBot</b> 会话中发送 <code>绑定通知</code> 完成绑定。</li>
      <li>收到“钉钉自动回复通知已绑定”后即可关闭本页。</li>
    </ol>
  </div>
</body>
</html>
"""


def render_terminal_halfblocks(matrix: Sequence[Sequence[bool]], *, border: int = 2) -> str:
    size = len(matrix)
    padded_size = size + 2 * border

    def is_dark(r: int, c: int) -> bool:
        mr = r - border
        mc = c - border
        if 0 <= mr < size and 0 <= mc < size:
            return matrix[mr][mc]
        return False

    lines: List[str] = []
    for r in range(0, padded_size, 2):
        chars: List[str] = []
        for c in range(padded_size):
            top = is_dark(r, c)
            bottom = is_dark(r + 1, c) if (r + 1) < padded_size else False
            # Inverted for dark terminal compatibility? Actually white background with black ink:
            # Using standard foreground=dark module on light background works best if light-on-dark is noted.
            # Use full/half block for dark modules (white=space, dark=block).
            if top and bottom:
                chars.append("█")
            elif top:
                chars.append("▀")
            elif bottom:
                chars.append("▄")
            else:
                chars.append(" ")
        lines.append("".join(chars))
    return "\n".join(lines)
