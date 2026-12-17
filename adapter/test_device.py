"""Unit tests for adapter/device.py output sample-rate handling."""

from __future__ import annotations

from io import BytesIO, StringIO
import os
import sys
import unittest
from unittest.mock import MagicMock, patch

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import device  # noqa: E402


class DeviceOutputRateTests(unittest.TestCase):
    def test_parse_output_rate_defaults_and_validation(self) -> None:
        self.assertEqual(device.parse_output_rate(None), 16_000)
        self.assertEqual(device.parse_output_rate(""), 16_000)
        self.assertEqual(device.parse_output_rate("16000"), 16_000)
        self.assertEqual(device.parse_output_rate("24000"), 24_000)
        with self.assertRaises(ValueError):
            device.parse_output_rate("48000")
        with self.assertRaises(ValueError):
            device.parse_output_rate("not-a-rate")

    def test_output_frame_geometry(self) -> None:
        self.assertEqual(device.output_frame_geometry(16_000), (320, 640))
        self.assertEqual(device.output_frame_geometry(24_000), (480, 960))
        with self.assertRaises(ValueError):
            device.output_frame_geometry(44_100)

    def test_read_frame_supports_640_and_960_byte_frames(self) -> None:
        raw_16k = bytes([0x11] * 640)
        self.assertEqual(device.read_frame(BytesIO(raw_16k), 640), raw_16k)

        raw_24k = bytes([0x22] * 960)
        self.assertEqual(device.read_frame(BytesIO(raw_24k), 960), raw_24k)

        with self.assertRaises(EOFError):
            device.read_frame(BytesIO(bytes(400)), 960)

    def test_synthesize_passes_configured_output_rate_to_ffmpeg(self) -> None:
        fake_media = b"FAKE_WAV"
        calls: list[list[str]] = []

        def fake_run(cmd, **kwargs):
            calls.append(cmd)
            res = MagicMock()
            res.stdout = fake_media
            return res

        with (
            patch.dict(
                os.environ,
                {
                    "AGENTTALK_TTS_SENSITIVITY": "general",
                    "AGENTTALK_TTS_PROVIDER": "edge-tts",
                    "AGENTTALK_OUTPUT_RATE": "24000",
                    "AGENTTALK_FFMPEG_BIN": "ffmpeg",
                    "AGENTTALK_EDGE_TTS_BIN": "edge-tts",
                },
                clear=False,
            ),
            patch.object(sys, "stdin", StringIO("Olá mundo")),
            patch.object(device.subprocess, "run", side_effect=fake_run),
        ):
            device.synthesize()

        self.assertEqual(len(calls), 2)
        ffmpeg_cmd = calls[1]
        self.assertEqual(ffmpeg_cmd[0], "ffmpeg")
        ar_idx = ffmpeg_cmd.index("-ar")
        self.assertEqual(ffmpeg_cmd[ar_idx + 1], "24000")


if __name__ == "__main__":
    unittest.main()
