"""Run: python -m unittest discover -s scripts -p test_sony_head_tracker_osc.py"""

import json
from pathlib import Path
import socket
import struct
import subprocess
import sys
import unittest

from sony_head_tracker_osc import orientation_message


class SonyOscTests(unittest.TestCase):
    def test_wire_order_normalization_and_padding(self):
        # Independently specified OSC bytes: address and type tag padded to 4.
        packet = orientation_message(json.dumps({
            "version": 2, "quaternion": [2, 0, 0, 2], "futureField": True,
        }).encode())
        self.assertEqual(packet[:20], b"/sony/head\0\0,ffff\0\0\0")
        x, y, z, w = struct.unpack(">4f", packet[20:])
        self.assertEqual((x, y), (0, 0))
        self.assertAlmostEqual(z, 2 ** -0.5, places=6)
        self.assertAlmostEqual(w, 2 ** -0.5, places=6)

    def test_invalid_telemetry_is_rejected(self):
        cases = [b"not json", b"\xff", b"[]", b"{}", b"{" * 9000,
                 b"[" * 2000 + b"]" * 2000]
        for version, quat in [(1, [1, 0, 0, 0]), (True, [1, 0, 0, 0]),
                              (2, None), (2, [1, 0, 0]), (2, [0, 0, 0, 0]),
                              (2, [True, 0, 0, 0]), (2, ["1", 0, 0, 0]),
                              (2, [float("nan"), 0, 0, 0]),
                              (2, [float("inf"), 0, 0, 0]),
                              (2, [10 ** 400, 0, 0, 0])]:
            cases.append(json.dumps({"version": version, "quaternion": quat}).encode())
        for data in cases:
            with self.subTest(data=data[:80]):
                with self.assertRaises(ValueError):
                    orientation_message(data)

    def test_cli_forwards_valid_sample_after_malformed_datagram(self):
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as receiver, \
                socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sender:
            receiver.bind(("127.0.0.1", 0))
            receiver.settimeout(5)
            # Reserve an ephemeral input port, then release it for the child.
            sender.bind(("127.0.0.1", 0))
            input_port = sender.getsockname()[1]
            sender.close()
            process = subprocess.Popen([
                sys.executable, str(Path(__file__).with_name("sony_head_tracker_osc.py")),
                "--json-port", str(input_port), "--osc-port", str(receiver.getsockname()[1]),
                "--osc-address", "/test",
            ], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            try:
                self.assertTrue(process.stdout.readline().startswith("Listening on "))
                with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as feed:
                    feed.sendto(b"bad json", ("127.0.0.1", input_port))
                    feed.sendto(b'{"version":2,"quaternion":[1,0,0,0]}',
                                ("127.0.0.1", input_port))
                packet, _ = receiver.recvfrom(1024)
                self.assertEqual(packet, b"/test\0\0\0,ffff\0\0\0" +
                                 struct.pack(">4f", 0, 0, 0, 1))
            finally:
                process.terminate()
                _, errors = process.communicate(timeout=5)
            self.assertIn("Ignored invalid telemetry (1)", errors)


if __name__ == "__main__":
    unittest.main()
