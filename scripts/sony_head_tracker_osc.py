#!/usr/bin/env python3
"""Forward Sony Head Tracker JSON telemetry to Omniphony (standard library only).

Run with --help for ports. Configure Omniphony's head_tracking.osc_address to
/sony/head and head_tracking.format to quat, then calibrate the sensor axes.
"""

import argparse
import json
import math
import socket
import struct
import sys


MAX_DATAGRAM = 8192


def osc_string(value):
    encoded = value.encode("utf-8") + b"\0"
    return encoded + b"\0" * (-len(encoded) % 4)


def orientation_message(data, address="/sony/head"):
    """Validate schema v2 and emit an OSC quaternion in Android x,y,z,w order.

    Keep the sensor's coordinate frame: Omniphony's three-pose calibration
    maps it to the listener frame. Do not treat Sony's axis-angle rotationVector
    as an Android rotation vector (the latter is a quaternion's vector part).
    """
    if len(data) > MAX_DATAGRAM:
        raise ValueError("telemetry datagram too large")
    try:
        sample = json.loads(data)
    except (ValueError, UnicodeDecodeError, RecursionError) as exc:
        raise ValueError("invalid telemetry JSON") from exc
    if not isinstance(sample, dict) or type(sample.get("version")) is not int:
        raise ValueError("missing telemetry version")
    if sample["version"] != 2:
        raise ValueError("unsupported telemetry version (expected 2)")
    quat = sample.get("quaternion")
    if not isinstance(quat, list) or len(quat) != 4:
        raise ValueError("quaternion must contain four numbers")
    try:
        if any(type(v) not in (int, float) or not math.isfinite(v) for v in quat):
            raise ValueError("quaternion must contain finite numbers")
        norm = math.hypot(*quat)
    except OverflowError as exc:
        raise ValueError("quaternion outside numeric range") from exc
    if not math.isfinite(norm) or norm < 1e-9:
        raise ValueError("degenerate quaternion")
    w, x, y, z = (v / norm for v in quat)
    return osc_string(address) + osc_string(",ffff") + struct.pack(">4f", x, y, z, w)


def port(value):
    number = int(value)
    if not 1 <= number <= 65535:
        raise argparse.ArgumentTypeError("port must be between 1 and 65535")
    return number


def osc_address(value):
    if not value.startswith("/") or any(c.isspace() or c == "\0" for c in value):
        raise argparse.ArgumentTypeError("OSC address must start with / and contain no whitespace or NUL")
    if len(value.encode("utf-8")) > 1024:
        raise argparse.ArgumentTypeError("OSC address is too long")
    return value


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--json-port", type=port, default=4243,
                        help="Sony JSON port (tracker --port + 1; default: 4243)")
    parser.add_argument("--osc-port", type=port, default=9000,
                        help="Omniphony OSC port (default: 9000)")
    parser.add_argument("--osc-address", type=osc_address, default="/sony/head",
                        help="must match head_tracking.osc_address (default: /sony/head)")
    args = parser.parse_args()
    if args.json_port == args.osc_port:
        parser.error("JSON and OSC ports must differ")
    try:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as source, \
                socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as target:
            # No SO_REUSEADDR: fail clearly if another telemetry consumer owns it.
            source.bind(("127.0.0.1", args.json_port))
            print(f"Listening on 127.0.0.1:{args.json_port}; OSC -> "
                  f"127.0.0.1:{args.osc_port}{args.osc_address}", flush=True)
            invalid = 0
            while True:
                try:
                    data, _ = source.recvfrom(MAX_DATAGRAM + 1)
                except OSError as exc:
                    # Winsock reports an oversized datagram instead of truncating.
                    if getattr(exc, "winerror", None) == 10040:
                        continue
                    raise
                try:
                    message = orientation_message(data, args.osc_address)
                except ValueError as exc:
                    invalid += 1
                    if invalid == 1 or invalid % 100 == 0:
                        print(f"Ignored invalid telemetry ({invalid}): {exc}", file=sys.stderr)
                    continue
                target.sendto(message, ("127.0.0.1", args.osc_port))
    except KeyboardInterrupt:
        return 0
    except OSError as exc:
        print(f"Sony OSC bridge: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
