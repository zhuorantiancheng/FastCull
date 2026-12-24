#!/usr/bin/env python3
"""Compare the culling sensor path with LibRaw on private, directly decodable RAW copies.

The callback checks the full camera buffer before GPU upload. This runs without
a window or graphics device. It does not measure rendering speed or display output.
"""
import argparse
import ctypes as c
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys

from raw_native_dispatch_check import Dispatch, EntropyFn, Frame, Params


class Camera(c.Structure):
    _fields_ = [(key, c.c_uint32) for key in ("abi", "width", "height", "filters")] + [
        ("xyz", c.c_float * 12), ("cbrt", c.c_void_p)]


CameraFn = c.CFUNCTYPE(c.c_int, c.c_void_p, c.c_void_p, c.POINTER(Camera))


def digest(address, length):
    return hashlib.sha256((c.c_ubyte * length).from_address(address)).hexdigest()


def probe(dll, raw, case, response, temperature=0, tint=0, entropy=None):
    uploads = []

    @CameraFn
    def camera(_, data, description):
        desc = description.contents
        if desc.abi != 2 or not data or not 0 < desc.width * desc.height <= 160_000_000:
            return -1
        uploads.append((desc.width, desc.height, desc.filters, bytes(desc.xyz).hex(),
                        digest(data, desc.width * desc.height * 8)))
        return response

    frame, info, error = Frame(), c.create_string_buffer(320), c.create_string_buffer(256)
    params = Params(abi=1, temperature=temperature, tint=tint)
    path = str(raw) if os.name == "nt" else os.fsencode(raw)
    status = dll.fc_raw_develop_resident_v1(
        path, c.byref(params), c.byref(frame), info, error, camera, None, entropy, None)
    try:
        if case == "cancel unpack":
            if status == 0 or uploads or frame.data or frame.owner or frame.length:
                raise RuntimeError("cancelled unpack committed a frame")
            return None
        if len(uploads) != 1 or (status != 0) != (response < 0):
            raise RuntimeError((raw.name, case, status, len(uploads), error.value))
        if response < 0:
            if frame.data or frame.owner:
                raise RuntimeError("cancelled develop returned an image")
            return uploads
        if (frame.width, frame.height) != uploads[0][:2] or frame.bits != 16 or frame.channels != 3:
            raise RuntimeError("unexpected frame layout")
        if response == 2:
            if frame.kind != 3 or frame.data or frame.owner:
                raise RuntimeError("resident upload returned a CPU frame")
        elif frame.kind != 2 or not frame.data or frame.length != frame.width * frame.height * 6:
            raise RuntimeError("GPU decline did not produce a complete RGB16 frame")
        # FCLinearInfo contains three elapsed times between linear_scale and make.
        return dict(camera=uploads[0], calibration=(info.raw[:168] + info.raw[192:]).hex(),
                    rgb=digest(frame.data, frame.length) if frame.data else None)
    finally:
        if frame.owner:
            dll.fc_raw_release(frame.owner)


def check_bayer(dll, raw, original):
    """Simulate a partial writer. A decline must retry LibRaw and a cancel must stop."""
    for response, case, reason in [(0, "decline unpack", 5), (-1, "cancel unpack", 6)]:
        seen = []

        @EntropyFn
        def entropy(_, samples, params):
            p = params.contents
            seen.append((p.abi, p.kind, p.channels))
            if p.abi == 3 and p.channels == 1 and p.width and p.height:
                c.memset(samples, 0xa5, min(p.width * p.height, 1_000_000) * 2)
            return response

        dll.fc_raw_develop_idle()
        result = probe(dll, raw, case, 2, entropy=entropy)
        dispatch = Dispatch()
        if not dll.fc_raw_last_unpack_dispatch(c.byref(dispatch)) or (
            dispatch.matched not in (3, 4, 5) or seen != [(3, dispatch.matched, 1)]
            or dispatch.reason != reason or dispatch.callback != 1
        ):
            raise RuntimeError((raw.name, case, seen, dispatch.matched, dispatch.reason))
        if response == 0 and result != original:
            raise RuntimeError(f"partial unpack affected fallback for {raw.name}")
    if probe(dll, raw, "retry after unpack cancel", 2) != original:
        raise RuntimeError(f"failed to recover after cancellation for {raw.name}")


def run(dll_path, files, bayer=False):
    dll = c.CDLL(str(dll_path))
    dll.fc_raw_develop_resident_v1.argtypes = [
        c.c_wchar_p if os.name == "nt" else c.c_char_p, c.POINTER(Params), c.POINTER(Frame),
        c.c_void_p, c.c_void_p, CameraFn, c.c_void_p, c.c_void_p, c.c_void_p]
    dll.fc_raw_release.argtypes = [c.c_void_p]
    dll.fc_raw_last_unpack_dispatch.argtypes = [c.POINTER(Dispatch)]
    dll.fc_raw_release.restype = dll.fc_raw_develop_idle.restype = None
    results = []
    for raw in files:
        dll.fc_raw_develop_idle()
        result = dict(name=raw.name, original=probe(dll, raw, "camera WB", 2),
                      manual=probe(dll, raw, "custom WB", 2, 5200, 7),
                      cancelled=probe(dll, raw, "cancel", -1),
                      fallback=probe(dll, raw, "decline", 0),
                      retry=probe(dll, raw, "reuse after decline", 2))
        if result["retry"] != result["original"] or result["fallback"]["camera"] != result["original"]["camera"]:
            raise RuntimeError(f"changed camera data after retry for {raw.name}")
        if bayer:
            check_bayer(dll, raw, result["original"])
        results.append(result)
    dll.fc_raw_develop_idle()
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dll", type=Path, required=True)
    parser.add_argument("--bayer-unpack", action="store_true",
                        help="also require and test ABI 3 unpack fallback for NEF, CR2 or Bayer DNG")
    parser.add_argument("--worker", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("files", nargs="+", type=Path)
    args = parser.parse_args()
    if args.worker:
        print(json.dumps(run(args.dll.resolve(), args.files, args.bayer_unpack)))
        return
    # The static CRT reads environment variables when the DLL is loaded.
    # Keep each variant in its own process, independent of the decoder cache.
    env = os.environ.copy()
    env.pop("FASTCULL_LIBRAW_PACK", None)
    flags = ["--bayer-unpack"] if args.bayer_unpack else []
    if args.bayer_unpack:
        env.pop("FASTCULL_LIBRAW_BAYER", None)
    variants = []
    for reference in (True, False):
        env.pop("FASTCULL_LIBRAW_SENSOR", None)
        if reference:
            env["FASTCULL_LIBRAW_SENSOR"] = "1"
        output = subprocess.check_output(
            [sys.executable, "-B", __file__, "--worker", "--dll", args.dll, *flags, *args.files],
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0), env=env)
        variants.append(json.loads(output))
    for baseline, candidate in zip(*variants, strict=True):
        for key in baseline:
            if candidate[key] != baseline[key]:
                raise RuntimeError(f"{baseline['name']} mismatch in {key}")
        print(baseline["name"], "OK", baseline["original"]["camera"][-1])


if __name__ == "__main__":
    main()
