#!/usr/bin/env python3
"""Render the ClipIt app icon (amber terminal prompt on a CRT card) and emit
assets/app-icon-1024.png, app-icon.ico and app-icon.icns. Pure Pillow, no
external rasterizer needed:

    python scripts/generate-icons.py
"""

from pathlib import Path

from PIL import Image, ImageDraw, ImageFilter

ASSETS = Path(__file__).resolve().parent.parent / "assets"
S = 4  # supersampling factor
SIZE = 1024

AMBER = (255, 176, 0, 255)
AMBER_BRIGHT = (255, 223, 138, 255)
BG_TOP = (26, 17, 7, 255)
BG_BOTTOM = (8, 5, 2, 255)
BEZEL = (92, 64, 22, 255)


def rounded_card_mask(size: int, margin: int, radius: int) -> Image.Image:
    mask = Image.new("L", (size, size), 0)
    draw = ImageDraw.Draw(mask)
    draw.rounded_rectangle(
        (margin, margin, size - margin, size - margin), radius=radius, fill=255
    )
    return mask


def render_icon() -> Image.Image:
    size = SIZE * S
    margin, radius = 72 * S, 206 * S

    # Card background: vertical warm-black gradient.
    card = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    gradient = Image.new("RGBA", (size, size))
    for y in range(size):
        t = y / size
        gradient.paste(
            tuple(
                int(BG_TOP[i] + (BG_BOTTOM[i] - BG_TOP[i]) * t) for i in range(4)
            ),
            (0, y, size, y + 1),
        )
    card.paste(gradient, (0, 0))

    draw = ImageDraw.Draw(card)

    # Ambient phosphor glow behind the mark.
    glow_bg = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    ImageDraw.Draw(glow_bg).ellipse(
        (196 * S, 208 * S, 856 * S, 812 * S), fill=(255, 176, 0, 44)
    )
    glow_bg = glow_bg.filter(ImageFilter.GaussianBlur(120 * S))
    card.alpha_composite(glow_bg)

    # Scanlines on their own layer: ImageDraw writes raw RGBA (no blending),
    # so semi-transparent strokes must go through alpha_composite.
    scan = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    scan_draw = ImageDraw.Draw(scan)
    for y in range(0, size, 14 * S):
        scan_draw.rectangle((0, y, size, y + 5 * S), fill=(0, 0, 0, 66))
    card.alpha_composite(scan)

    # The mark: terminal prompt chevron + block cursor.
    mark = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    mark_draw = ImageDraw.Draw(mark)
    stroke = 96 * S
    apex = (532 * S, 512 * S)
    top = (326 * S, 326 * S)
    bottom = (326 * S, 698 * S)
    mark_draw.line([top, apex], fill=AMBER, width=stroke)
    mark_draw.line([apex, bottom], fill=AMBER, width=stroke)
    for point in (top, apex, bottom):
        r = stroke // 2
        mark_draw.ellipse(
            (point[0] - r, point[1] - r, point[0] + r, point[1] + r), fill=AMBER
        )
    cursor = (622 * S, 502 * S, 758 * S, 746 * S)
    mark_draw.rectangle(cursor, fill=AMBER)

    # Outer glow, then the crisp mark with a brighter core.
    glow = mark.filter(ImageFilter.GaussianBlur(30 * S))
    card.alpha_composite(Image.blend(Image.new("RGBA", glow.size, (0, 0, 0, 0)), glow, 0.85))
    card.alpha_composite(mark)
    core = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    core_draw = ImageDraw.Draw(core)
    core_stroke = 28 * S
    core_draw.line([top, apex], fill=AMBER_BRIGHT, width=core_stroke)
    core_draw.line([apex, bottom], fill=AMBER_BRIGHT, width=core_stroke)
    for point in (top, apex, bottom):
        r = core_stroke // 2
        core_draw.ellipse(
            (point[0] - r, point[1] - r, point[0] + r, point[1] + r),
            fill=AMBER_BRIGHT,
        )
    inset = 38 * S
    core_draw.rectangle(
        (cursor[0] + inset, cursor[1] + inset, cursor[2] - inset, cursor[3] - inset),
        fill=AMBER_BRIGHT,
    )
    card.alpha_composite(core.filter(ImageFilter.GaussianBlur(16 * S)))

    # CRT bezel: a subtle inner ring.
    draw.rounded_rectangle(
        (margin + 12 * S, margin + 12 * S, size - margin - 12 * S, size - margin - 12 * S),
        radius=radius - 12 * S,
        outline=BEZEL,
        width=6 * S,
    )

    # Clip to the rounded card and downsample.
    out = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    out.paste(card, (0, 0), rounded_card_mask(size, margin, radius))
    return out.resize((SIZE, SIZE), Image.LANCZOS)


def main() -> None:
    icon = render_icon()
    ASSETS.mkdir(exist_ok=True)
    icon.save(ASSETS / "app-icon-1024.png")

    ico_sizes = [(n, n) for n in (256, 128, 64, 48, 32, 24, 16)]
    icon.resize((256, 256), Image.LANCZOS).save(
        ASSETS / "app-icon.ico", sizes=ico_sizes, bitmap_format="png"
    )

    icns_sizes = [(n, n) for n in (512, 256, 128, 64, 32, 16)]
    icon.save(
        ASSETS / "app-icon.icns",
        append_images=[icon.resize(s, Image.LANCZOS) for s in icns_sizes],
    )
    print("wrote", ASSETS / "app-icon-1024.png")
    print("wrote", ASSETS / "app-icon.ico")
    print("wrote", ASSETS / "app-icon.icns")


if __name__ == "__main__":
    main()
