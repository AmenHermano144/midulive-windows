#!/usr/bin/env python3
"""Genera resources/Midulive.ico: una antena de emisión en pixel-art sobre el mismo
cuadrado oscuro redondeado que los iconos de midterm y Mini.

Requiere Pillow.  Uso: python scripts/make-icon.py [preview.png]
"""
import sys
from pathlib import Path

from PIL import Image, ImageDraw

SIZE = 1024
SS = 4  # supersampling para suavizar el borde redondeado

INKS = {
    "L": (237, 237, 237),  # claro
    "M": (163, 163, 168),  # gris medio
    "B": (87, 168, 255),  # acento
}

# Punto en directo (acento) con dos ondas a cada lado; la exterior, más tenue.
ART = [
    "..M...........M..",
    ".M.............M.",
    "M...L.......L...M",
    "M..L...BBB...L..M",
    "M..L...BBB...L..M",
    "M..L...BBB...L..M",
    "M...L.......L...M",
    ".M.............M.",
    "..M...........M..",
]
PITCH = 38
CELL = PITCH - 4


def draw() -> Image.Image:
    s = SIZE * SS
    img = Image.new("RGBA", (s, s), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    # Cuerpo: en Windows los iconos llenan casi todo su cuadro (margen de 32).
    d.rounded_rectangle(
        (32 * SS, 32 * SS, 992 * SS - 1, 992 * SS - 1),
        radius=200 * SS,
        fill=(11, 11, 11, 255),
        outline=(41, 41, 41, 255),
        width=6 * SS,
    )
    width = PITCH * (len(ART[0]) - 1) + CELL
    height = PITCH * (len(ART) - 1) + CELL
    ox, oy = (SIZE - width) // 2, (SIZE - height) // 2
    for r, row in enumerate(ART):
        for c, ch in enumerate(row):
            if ch in INKS:
                x, y = (ox + c * PITCH) * SS, (oy + r * PITCH) * SS
                d.rectangle((x, y, x + CELL * SS - 1, y + CELL * SS - 1), fill=INKS[ch])
    return img.resize((SIZE, SIZE), Image.LANCZOS)


def main() -> None:
    root = Path(__file__).resolve().parent.parent
    master = draw()
    if len(sys.argv) > 1:  # vista previa: python scripts/make-icon.py preview.png
        master.save(sys.argv[1])
        return
    out = root / "resources" / "Midulive.ico"
    master.save(out, sizes=[(s, s) for s in (16, 20, 24, 32, 40, 48, 64, 96, 128, 256)])
    print(f"Listo: {out}")


if __name__ == "__main__":
    main()
