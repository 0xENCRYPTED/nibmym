"""Генерирует значок nibmym: assets/icon.ico (16–256 px) и assets/icon.png (256 px).

Тёмный скруглённый квадрат и зелёные столбики эквалайзера акцентным цветом
приложения (#5ce07a). Рисуется в 1024 px и уменьшается с сглаживанием — так края
чистые на любом размере.

Запуск: python assets/make_icon.py   (нужен Pillow)
"""

from pathlib import Path

from PIL import Image, ImageDraw

HERE = Path(__file__).resolve().parent
S = 1024
BG = (18, 18, 18, 255)       # как фон приложения
ACCENT = (92, 224, 122, 255)  # #5ce07a — акцент приложения

# Высоты столбиков (доля от высоты значка); по центру по вертикали.
BARS = [0.34, 0.62, 0.46, 0.74, 0.40]


def draw() -> Image.Image:
    img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    d.rounded_rectangle((0, 0, S - 1, S - 1), radius=int(S * 0.23), fill=BG)

    bar_w = int(S * 0.105)
    gap = int(S * 0.055)
    total = len(BARS) * bar_w + (len(BARS) - 1) * gap
    x = (S - total) // 2
    for h in BARS:
        bh = int(S * h)
        y0 = (S - bh) // 2
        d.rounded_rectangle((x, y0, x + bar_w, y0 + bh), radius=bar_w // 2, fill=ACCENT)
        x += bar_w + gap
    return img


def main() -> None:
    big = draw()
    sizes = [16, 20, 24, 32, 40, 48, 64, 128, 256]
    big.resize((256, 256), Image.LANCZOS).save(HERE / "icon.png")
    big.save(HERE / "icon.ico", sizes=[(s, s) for s in sizes])
    print("готово:", HERE / "icon.ico", HERE / "icon.png")


if __name__ == "__main__":
    main()
