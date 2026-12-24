"""Check that the pixel verifier validates mouse reports."""

import unittest

from scripts.vt_interop import check_pixels

PRESS = b"\x1b[<0;21;30M"
MOTION = b"\x1b[<32;21;30M"
RELEASE = b"\x1b[<0;21;30m"


def pixel_probe(tracking, *events, mods=0):
    return {
        "probe": {
            "group": "mouse",
            "name": f"{tracking}/1016/0",
            "steps": [
                f"\x1b[?{tracking}h\x1b[?1016h",
                *(
                    {"mouse": kind, "position": [20, 29], "mods": mods}
                    for kind in ("PRESS", "MOTION", "RELEASE")
                ),
            ],
        },
        "term41": {"events": [list(event) for event in events]},
    }


class PixelInteropTests(unittest.TestCase):
    def test_tracking_modes(self):
        check_pixels(
            [
                pixel_probe(9, PRESS, b"", b""),
                pixel_probe(1000, PRESS, b"", RELEASE),
                pixel_probe(1002, PRESS, MOTION, RELEASE),
                pixel_probe(1003, PRESS, MOTION, RELEASE),
            ]
        )

    def test_missing_pixel_motion_or_release_is_an_error(self):
        for tracking in (1002, 1003):
            with (
                self.subTest(tracking=tracking),
                self.assertRaisesRegex(ValueError, "missing motion"),
            ):
                check_pixels([pixel_probe(tracking, PRESS, b"", RELEASE)])
        for tracking in (1000, 1002, 1003):
            with self.subTest(tracking=tracking):
                motion = b"" if tracking == 1000 else MOTION
                with self.assertRaisesRegex(ValueError, "missing release"):
                    check_pixels([pixel_probe(tracking, PRESS, motion, b"")])

    def test_suppressed_pixel_events_are_an_error(self):
        with self.assertRaisesRegex(ValueError, "unexpected motion"):
            check_pixels([pixel_probe(1000, PRESS, MOTION, RELEASE)])
        with self.assertRaisesRegex(ValueError, "unexpected release"):
            check_pixels([pixel_probe(9, PRESS, b"", RELEASE)])

    def test_duplicate_press_does_not_count_as_motion_or_release(self):
        with self.assertRaisesRegex(ValueError, "button field"):
            check_pixels([pixel_probe(1003, PRESS, PRESS, RELEASE)])
        with self.assertRaisesRegex(ValueError, "suffix"):
            check_pixels([pixel_probe(1003, PRESS, MOTION, PRESS)])

    def test_pixel_button_field_includes_modifiers_except_in_x10(self):
        check_pixels([pixel_probe(9, PRESS, b"", b"", mods=7)])
        for mods, bits in [(1, 4), (2, 16), (4, 8), (7, 28)]:
            with self.subTest(mods=mods):
                check_pixels(
                    [
                        pixel_probe(
                            1003,
                            f"\x1b[<{bits};21;30M".encode(),
                            f"\x1b[<{bits + 32};21;30M".encode(),
                            f"\x1b[<{bits};21;30m".encode(),
                            mods=mods,
                        )
                    ]
                )

    def test_pixel_reports_reject_wrong_button_or_modifier_bits(self):
        for field in (17, 18, 0, 8, 80):
            with (
                self.subTest(field=field),
                self.assertRaisesRegex(ValueError, "release button field"),
            ):
                check_pixels(
                    [
                        pixel_probe(
                            1003,
                            b"\x1b[<16;21;30M",
                            b"\x1b[<48;21;30M",
                            f"\x1b[<{field};21;30m".encode(),
                            mods=2,
                        )
                    ]
                )
