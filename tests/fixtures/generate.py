#!/usr/bin/env python3
"""Regenerate the synthetic example pairs (requires numpy and Pillow).

The reference is computed here from an analytic scene and an independently
specified descending curve, rather than exported using CurveLab itself.
"""

from pathlib import Path
import struct

import numpy as np
from PIL import Image

DIRECTORY = Path(__file__).parent
# Linear sRGB (D65) to linear ProPhoto RGB (D50), from CSS Color 4 matrices.
PROPHOTO = np.array([
    [0.5292769776226118, 0.330154501978493, 0.1405685203988956],
    [0.09836585954044923, 0.8734707129069618, 0.028163427552589018],
    [0.016875340921386848, 0.11765941425612084, 0.8654652448224923],
])
DISPLAY = np.linalg.inv(PROPHOTO)


def smoothstep(value):
    t = np.clip(value, 0.0, 1.0)
    return t * t * (3.0 - 2.0 * t)


def mix(low, high, weight):
    return np.asarray(low) * (1.0 - weight[..., None]) + np.asarray(high) * weight[..., None]


def srgb_decode(value):
    return np.where(value <= 0.04045, value / 12.92, ((value + 0.055) / 1.055) ** 2.4)


def srgb_encode(value):
    value = np.clip(value, 0.0, 1.0)
    return np.where(value <= 0.0031308, 12.92 * value, 1.055 * value ** (1 / 2.4) - 0.055)


def prophoto_encode(value):
    value = np.clip(value, 0.0, 1.0)
    return np.where(value <= 1 / 512, 16 * value, value ** (1 / 1.8))


def prophoto_decode(value):
    return np.where(value <= 1 / 32, value / 16, value ** 1.8)


def pixel_grid(width, height):
    return np.meshgrid(np.arange(width) + 0.5, np.arange(height) + 0.5)


def landscape(width, height, monochrome=False):
    """An original geometric landscape, with no imported image assets."""
    px, py = pixel_grid(width, height)
    x, y = px / width, py / height
    sky = mix([0.24, 0.42, 0.57], [0.87, 0.70, 0.48], smoothstep(y / 0.62))
    sun_distance = np.hypot((x - 0.52) * width, (y - 0.28) * height)
    sun = 1.0 - smoothstep((sun_distance - 28.0) / 1.5)
    scene = mix(sky, [0.88, 0.78, 0.62], sun)

    skyline = np.interp(x, [0, .13, .27, .39, .55, .68, .87, 1],
                        [.49, .43, .32, .51, .38, .48, .34, .50])
    far = smoothstep((y - skyline) * height / 2)
    far_color = mix([0.45, 0.48, 0.60], [0.36, 0.40, 0.52], smoothstep(y))
    scene = mix(scene, far_color, far)

    skyline = np.interp(x, [0, .15, .31, .48, .64, .77, 1],
                        [.61, .50, .58, .38, .57, .53, .42])
    near = smoothstep((y - skyline) * height / 2)
    scene = mix(scene, [0.26, 0.38, 0.43], near)

    waves = 0.5 + 0.5 * np.sin(y * 135.0 + np.sin(x * 27.0))
    water = mix([0.23, 0.43, 0.52], [0.37, 0.58, 0.61], waves)
    scene = mix(scene, water, smoothstep((y - 0.68) * height / 2))
    reflection = np.exp(-((x - 0.52) / (0.08 + 0.33 * (y - 0.68).clip(0))) ** 2)
    scene = mix(scene, [0.79, 0.64, 0.43], reflection * waves * (y > 0.69) * 0.55)

    if monochrome:
        return scene @ np.array([0.2126, 0.7152, 0.0722])
    return scene


def to_negative(positive, monochrome):
    working = srgb_decode(positive)
    if not monochrome:
        working = working @ PROPHOTO.T
    # The known descending working-space curve is y = 1 - x.
    raw = prophoto_decode(1.0 - prophoto_encode(working))
    if not monochrome:
        raw = raw @ DISPLAY.T
    assert np.min(raw) >= 0.0 and np.max(raw) <= 1.0
    return raw


def to_positive(raw, monochrome):
    working = raw if monochrome else raw @ PROPHOTO.T
    linear = prophoto_decode(1.0 - prophoto_encode(working))
    if not monochrome:
        linear = linear @ DISPLAY.T
    return srgb_encode(linear)


def add_damage_and_clone(raw):
    """Return a damaged original and the known elliptical clone result."""
    height, width = raw.shape[:2]
    px, py = pixel_grid(width, height)
    distance = np.hypot((px - .75 * width) / (.0625 * width),
                        (py - .1875 * height) / (.046875 * width))
    # Damage is entirely inside the full-opacity part of the clone mask.
    damage = 1.0 - smoothstep((distance - 0.40) / 0.15)
    damaged = mix(raw, [0.25, 0.12, 0.20], damage)
    original = np.rint(damaged * 65535).astype(np.uint16)
    linear = original.astype(np.float64) / 65535
    mask = 1.0 - smoothstep((distance - 0.75) / 0.25)
    # The normalized clone anchors differ by half the image width and have
    # identical y coordinates, giving an integer displacement in pixels.
    donor = np.roll(linear, width // 2, axis=1)
    cloned = mix(linear, donor, mask)
    return original, cloned


# Equivalent to the clone ellipse and linear exposure correction in the example.
# LocalExposure2012 uses four exposure stops per unit.
XMP = b'''<x:xmpmeta xmlns:x="adobe:ns:meta/">
<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
<rdf:Description rdf:about="" xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/">
  <crs:RetouchAreas><rdf:Seq>
    <rdf:li crs:SpotType="clone" crs:SourceX="0.25" crs:OffsetY="0.1875" crs:Opacity="1" crs:Feather="0.25">
      <crs:Masks><rdf:Seq>
        <rdf:li crs:What="Mask/Ellipse" crs:X="0.75" crs:Y="0.1875" crs:SizeX="0.0625" crs:SizeY="0.046875" crs:Alpha="0"/>
      </rdf:Seq></crs:Masks>
    </rdf:li>
  </rdf:Seq></crs:RetouchAreas>
  <crs:MaskGroupBasedCorrections><rdf:Seq>
    <rdf:li crs:What="Correction" crs:CorrectionAmount="1" crs:LocalExposure2012="0.0625">
      <crs:CorrectionMasks><rdf:Seq>
        <rdf:li crs:What="Mask/Gradient" crs:ZeroX="0.55" crs:ZeroY="0.5" crs:FullX="0.95" crs:FullY="0.5"/>
      </rdf:Seq></crs:CorrectionMasks>
    </rdf:li>
  </rdf:Seq></crs:MaskGroupBasedCorrections>
</rdf:Description>
</rdf:RDF>
</x:xmpmeta>'''


def save_dng(name, samples, xmp=None):
    # A minimal, uncompressed classic TIFF LinearRaw DNG. The default 16-bit
    # sample normalization uses white level 65535 and black level 0.
    height, width = samples.shape[:2]
    channels = samples.shape[2] if samples.ndim == 3 else 1
    pixels = samples.astype("<u2").tobytes()
    # TIFF type IDs for BYTE, SHORT and LONG, with one full-image strip.
    tags = [
        (256, 4, struct.pack("<I", width)),
        (257, 4, struct.pack("<I", height)),
        (258, 3, struct.pack("<H", 16) * channels),
        (259, 3, struct.pack("<H", 1)),
        (262, 3, struct.pack("<H", 34892)),  # LinearRaw
        (273, 4, struct.pack("<I", 8)),
        (277, 3, struct.pack("<H", channels)),
        (278, 4, struct.pack("<I", height)),
        (279, 4, struct.pack("<I", len(pixels))),
        (284, 3, struct.pack("<H", 1)),
        (50706, 1, bytes([1, 4, 0, 0])),
        (50707, 1, bytes([1, 1, 0, 0])),
    ]
    if xmp is not None:
        tags.append((700, 1, xmp))
    # Values longer than four bytes follow the IFD, at word-aligned offsets.
    directory_offset = 8 + len(pixels)
    data_offset = directory_offset + 2 + len(tags) * 12 + 4
    entries, extra = [], bytearray()
    for tag, kind, value in sorted(tags):
        count = len(value) // {1: 1, 3: 2, 4: 4}[kind]
        if len(value) > 4:
            field = struct.pack("<I", data_offset + len(extra))
            extra.extend(value)
            if len(extra) % 2:
                extra.append(0)
        else:
            field = value.ljust(4, b"\0")
        entries.append(struct.pack("<HHI", tag, kind, count) + field)
    header = struct.pack("<2sHI", b"II", 42, directory_offset)
    directory = struct.pack("<H", len(tags)) + b"".join(entries) + struct.pack("<I", 0)
    (DIRECTORY / name).write_bytes(header + pixels + directory + extra)


def save_reference(name, positive):
    pixels = np.rint(positive * 255).astype(np.uint8)
    Image.fromarray(pixels).save(DIRECTORY / name, quality=100, subsampling=0)


def main():
    raw = to_negative(landscape(384, 256), monochrome=False)
    original, edited = add_damage_and_clone(raw)
    width = original.shape[1]
    weight = smoothstep(((np.arange(width) + 0.5) / width - 0.55) / 0.40)
    edited = np.clip(edited * (2.0 ** (0.25 * weight))[None, :, None], 0.0, 1.0)
    save_dng("color-negative.dng", original, XMP)
    save_reference("color-reference.jpg", to_positive(edited, monochrome=False))

    raw = to_negative(landscape(320, 216, monochrome=True), monochrome=True)
    original = np.rint(raw * 65535).astype(np.uint16)
    save_dng("monochrome-negative.dng", original)
    save_reference("monochrome-reference.jpg", to_positive(original / 65535, monochrome=True))


if __name__ == "__main__":
    main()
