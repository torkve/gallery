#!/usr/bin/env python3
"""Generates the synthetic "phone photos" for the emulator end-to-end procedure.

  e2e-media.py photo OUT.jpg --seed N [--gps LAT,LON] [--taken 'YYYY:MM:DD HH:MM:SS']
  e2e-media.py video OUT.mp4 --seconds S [--size WxH] [--bitrate 8M]   (needs ffmpeg)

Photos are noise-free gradients with a unique seed so every file has its own SHA-256;
--gps writes a GPS IFD (degrees/minutes/seconds rationals) to check that the app uploads
the unredacted original (ACCESS_MEDIA_LOCATION + MediaStore.setRequireOriginal).
"""
import argparse
import subprocess
import sys

from PIL import Image, ImageDraw
from PIL.TiffImagePlugin import IFDRational


def dms(value: float):
    """Degrees/minutes/seconds rationals, seconds to 1/1000. Rounded once, on the total,
    so a component never reaches 60 (python3 -m doctest android/scripts/e2e-media.py):

    >>> [float(x) for x in dms(1.2)]
    [1.0, 12.0, 0.0]
    >>> [float(x) for x in dms(-59.99999999)]
    [60.0, 0.0, 0.0]
    >>> [float(x) for x in dms(55.751244)]
    [55.0, 45.0, 4.478]
    """
    total = round(abs(value) * 3600 * 1000)  # thousandths of an arcsecond
    d, rest = divmod(total, 3600 * 1000)
    m, s = divmod(rest, 60 * 1000)
    return (IFDRational(d, 1), IFDRational(m, 1), IFDRational(s, 1000))


def photo(out, seed, gps, taken):
    img = Image.new("RGB", (1600, 1200))
    px = img.load()
    for y in range(0, 1200, 4):
        for x in range(0, 1600, 4):
            c = ((x * (seed + 3)) % 256, (y * (seed + 7)) % 256, (seed * 37) % 256)
            for dy in range(4):
                for dx in range(4):
                    px[x + dx, y + dy] = c
    ImageDraw.Draw(img).text((40, 40), f"gallery e2e photo {seed}", fill=(255, 255, 255))
    exif = Image.Exif()
    exif[0x010F] = "GalleryE2E"          # Make
    exif[0x0110] = "Emulator"            # Model
    # Pillow < 9.2 writes nested IFDs only when assigned as dicts.
    exif[0x8769] = {0x9003: taken}       # Exif IFD: DateTimeOriginal
    if gps:
        lat, lon = gps
        exif[0x8825] = {                 # GPS IFD
            1: "N" if lat >= 0 else "S", 2: dms(lat),
            3: "E" if lon >= 0 else "W", 4: dms(lon),
        }
    img.save(out, "JPEG", quality=90, exif=exif)


def video(out, seconds, size, bitrate):
    subprocess.run(["ffmpeg", "-loglevel", "error", "-y", "-f", "lavfi", "-i",
                    f"testsrc2=size={size}:rate=30:duration={seconds}",
                    "-f", "lavfi", "-i", f"sine=frequency=440:duration={seconds}",
                    "-c:v", "libx264", "-b:v", bitrate, "-pix_fmt", "yuv420p",
                    "-c:a", "aac", "-shortest", "-movflags", "+faststart", out], check=True)


def main():
    p = argparse.ArgumentParser()
    p.add_argument("kind", choices=["photo", "video"])
    p.add_argument("out")
    p.add_argument("--seed", type=int, default=1)
    p.add_argument("--gps")
    p.add_argument("--taken", default="2026:11:28 12:00:00")
    p.add_argument("--seconds", type=int, default=3)
    p.add_argument("--size", default="640x480")
    p.add_argument("--bitrate", default="1M")
    a = p.parse_args()
    if a.kind == "photo":
        gps = tuple(float(v) for v in a.gps.split(",")) if a.gps else None
        photo(a.out, a.seed, gps, a.taken)
    else:
        video(a.out, a.seconds, a.size, a.bitrate)


if __name__ == "__main__":
    sys.exit(main())
