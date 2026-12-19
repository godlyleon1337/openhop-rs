# -*- coding: utf-8 -*-
"""Embed assets/icon.ico into the built exe's PE resources (RT_ICON + RT_GROUP_ICON).

Run after `cargo build --release`:  python embed_icon.py target/release/openhop-rs.exe
Uses pywin32's BeginUpdateResource/UpdateResource/EndUpdateResource for a clean PE rewrite.
"""
import os
import struct
import sys

import win32api

RT_ICON = 3
RT_GROUP_ICON = 14
LANG_EN_US = 0x0409

HERE = os.path.dirname(os.path.abspath(__file__))
ICO = os.path.join(HERE, "assets", "icon.ico")


def load_ico(path):
    data = open(path, "rb").read()
    reserved, typ, count = struct.unpack_from("<HHH", data, 0)
    assert reserved == 0 and typ == 1, "not an ICO file"
    images = []
    for i in range(count):
        w, h, colorcount, res, planes, bitcount, size, offset = struct.unpack_from(
            "<BBBBHHII", data, 6 + i * 16
        )
        images.append(
            {
                "w": w,
                "h": h,
                "colorcount": colorcount,
                "planes": planes,
                "bitcount": bitcount,
                "data": data[offset : offset + size],
            }
        )
    return images


def main(exe):
    images = load_ico(ICO)
    # GRPICONDIR + GRPICONDIRENTRY (14 bytes each)
    grp = bytearray(struct.pack("<HHH", 0, 1, len(images)))
    for idx, im in enumerate(images, start=1):
        grp += struct.pack(
            "<BBBBHHIH",
            im["w"],
            im["h"],
            im["colorcount"],
            0,
            im["planes"],
            im["bitcount"],
            len(im["data"]),
            idx,
        )

    h = win32api.BeginUpdateResource(exe, False)
    for idx, im in enumerate(images, start=1):
        win32api.UpdateResource(h, RT_ICON, idx, im["data"], LANG_EN_US)
    win32api.UpdateResource(h, RT_GROUP_ICON, 1, bytes(grp), LANG_EN_US)
    win32api.EndUpdateResource(h, False)
    print(f"embedded {len(images)} icon images into {exe}")


if __name__ == "__main__":
    target = sys.argv[1] if len(sys.argv) > 1 else os.path.join(HERE, "target", "release", "openhop-rs.exe")
    main(target)
