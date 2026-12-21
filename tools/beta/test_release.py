#!/usr/bin/env python3
"""Tests of tools/beta/release.py: unpacking the zips of other systems, the check of debug and
profile builds, the Windows list of files, the hardening of the Windows and Linux binaries,
the keys a release needs, and what must say that the commit passed CI and the test against
the last release (with a stand-in for gh).

    python3 -I tools/beta/test_release.py
"""

import contextlib
import hashlib
import importlib.util
import io
import os
import pathlib
import shutil
import stat
import subprocess
import tempfile
import unittest
import warnings
import sys
import zipfile

sys.dont_write_bytecode = True  # no __pycache__ in the repository
HERE = pathlib.Path(__file__).resolve().parent


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


release = load("beta_release", HERE / "release.py")


def make_zip(path, entries):
    """Writes a zip of `entries`: (name, bytes) for files, (name, None) for folders and
    (name, "->target") for links, as ditto stores them."""
    with zipfile.ZipFile(path, "w") as z, warnings.catch_warnings():
        warnings.simplefilter("ignore")  # a repeated name, on purpose
        for name, data in entries:
            info = zipfile.ZipInfo(name)
            if data is None:
                info.external_attr = (stat.S_IFDIR | 0o755) << 16
                z.writestr(info, b"")
            elif isinstance(data, str):
                info.external_attr = (stat.S_IFLNK | 0o777) << 16
                z.writestr(info, data[2:].encode())
            else:
                info.external_attr = (stat.S_IFREG | 0o644) << 16
                z.writestr(info, data)


def elf(relro=True, bind_now="flags", runpath="$ORIGIN", rpath=None, protected=True,
        stripped=False, needed=()):
    """A 64-bit ELF file with what the Linux checks read: a RELRO segment or not, symbols
    bound at start (by DT_FLAGS, DT_FLAGS_1, DT_BIND_NOW or not at all), its RUNPATH, RPATH
    and the libraries it needs in the dynamic segment, and the stack protector's symbol
    among its dynamic ones or not; with its sections, or stripped of them. Loaded at an
    address other than its place in the file, as libraries are."""
    base = 0x400000
    strings = bytearray(b"\0")

    def string(text):
        at = len(strings)
        strings.extend(text.encode() + b"\0")
        return at

    if protected:
        string("__stack_chk_fail")
    string("memcpy")
    dynamic = [(1, string(library)) for library in needed]
    if runpath is not None:
        dynamic.append((29, string(runpath)))
    if rpath is not None:
        dynamic.append((15, string(rpath)))
    if bind_now == "flags":
        dynamic.append((30, 0x8))
    elif bind_now == "flags_1":
        dynamic.append((0x6FFFFFFB, 0x1))
    elif bind_now == "bind_now":
        dynamic.append((24, 0))
    symbols = bytes(24)
    kinds = [1, 2] + ([0x6474E552] if relro else [])
    phoff = 64
    strings_at = phoff + 56 * len(kinds)
    symbols_at = strings_at + len(strings)
    dynamic_at = symbols_at + len(symbols)
    dynamic = [(5, base + strings_at), (10, len(strings))] + dynamic + [(0, 0)]
    dynamic_bytes = b"".join(t.to_bytes(8, "little") + v.to_bytes(8, "little")
                             for t, v in dynamic)
    shoff = dynamic_at + len(dynamic_bytes)
    size = shoff + (0 if stripped else 4 * 64)

    def segment(kind):
        offset, length = (0, size) if kind == 1 else (dynamic_at, len(dynamic_bytes))
        if kind == 0x6474E552:
            offset, length = dynamic_at, len(dynamic_bytes)
        return (kind.to_bytes(4, "little") + bytes(4) + offset.to_bytes(8, "little")
                + (base + offset).to_bytes(8, "little") + bytes(8)
                + length.to_bytes(8, "little") + length.to_bytes(8, "little") + bytes(8))

    def section(kind, at, length, link):
        return ((0).to_bytes(4, "little") + kind.to_bytes(4, "little") + bytes(16)
                + at.to_bytes(8, "little") + length.to_bytes(8, "little")
                + link.to_bytes(4, "little") + bytes(20))

    header = (b"\x7fELF" + bytes([2, 1, 1]) + bytes(9) + (3).to_bytes(2, "little")
              + (62).to_bytes(2, "little") + (1).to_bytes(4, "little") + bytes(8)
              + phoff.to_bytes(8, "little") + (0 if stripped else shoff).to_bytes(8, "little")
              + bytes(4) + (64).to_bytes(2, "little") + (56).to_bytes(2, "little")
              + len(kinds).to_bytes(2, "little") + (64).to_bytes(2, "little")
              + (0 if stripped else 4).to_bytes(2, "little") + bytes(2))
    program = b"".join(segment(kind) for kind in kinds)
    sections = b"" if stripped else (
        bytes(64) + section(3, strings_at, len(strings), 0)
        + section(11, symbols_at, len(symbols), 1)
        + section(6, dynamic_at, len(dynamic_bytes), 1))
    return header + program + bytes(strings) + symbols + dynamic_bytes + sections


def macho(*archs, fat64=False):
    """The header of a Mach-O file built for `archs` (lipo's names, or a CPU type's number):
    a thin 64-bit file for one, a universal (fat) file for more, with 64-bit slice entries
    when `fat64`."""
    cpu = {"arm64": 0x0100000C, "x86_64": 0x01000007}
    types = [cpu.get(arch, arch) for arch in archs]
    if len(types) == 1:
        return b"\xcf\xfa\xed\xfe" + types[0].to_bytes(4, "little") + bytes(24)
    magic = b"\xca\xfe\xba\xbf" if fat64 else b"\xca\xfe\xba\xbe"
    entries = b""
    for at, kind in enumerate(types):
        offset = 0x4000 * (at + 1)
        if fat64:
            entries += (kind.to_bytes(4, "big") + bytes(4) + offset.to_bytes(8, "big")
                        + (0x1000).to_bytes(8, "big") + (14).to_bytes(4, "big") + bytes(4))
        else:
            entries += (kind.to_bytes(4, "big") + bytes(4) + offset.to_bytes(4, "big")
                        + (0x1000).to_bytes(4, "big") + (14).to_bytes(4, "big"))
    return magic + len(types).to_bytes(4, "big") + entries


class Unzip(unittest.TestCase):
    def setUp(self):
        self.tmp = pathlib.Path(tempfile.mkdtemp(prefix="fogata-release-test-"))
        self.dest = self.tmp / "work" / "macos"
        self.outside = self.tmp / "outside"
        self.outside.mkdir()

    def tearDown(self):
        for root, dirs, files in os.walk(self.tmp, topdown=False):
            for name in files + dirs:
                path = os.path.join(root, name)
                if os.path.islink(path) or not os.path.isdir(path):
                    os.unlink(path)
                else:
                    os.rmdir(path)
        os.rmdir(self.tmp)

    def unzip(self, entries):
        archive = self.tmp / "app.zip"
        make_zip(archive, entries)
        release.unzip(archive, self.dest)

    def nothing_outside(self):
        self.assertEqual(list(self.outside.iterdir()), [])
        self.assertEqual(sorted(p.name for p in self.tmp.iterdir()),
                         ["app.zip", "outside", "work"])

    @unittest.skipIf(os.name == "nt", "the release is made on Linux or macOS; links a Mac "
                     "bundle holds do not resolve on Windows as they do there")
    def test_an_app_bundle_keeps_its_links(self):
        self.unzip([
            ("Fogata.app/", None),
            ("Fogata.app/Contents/Frameworks/F.framework/Versions/A/F", b"engine"),
            ("Fogata.app/Contents/Frameworks/F.framework/Versions/Current", "->A"),
            ("Fogata.app/Contents/Frameworks/F.framework/F", "->Versions/Current/F"),
            ("Fogata.app/Contents/Frameworks/G.framework/G", "->../F.framework/F"),
        ])
        frameworks = self.dest / "Fogata.app/Contents/Frameworks"
        self.assertEqual((frameworks / "F.framework/F").read_bytes(), b"engine")
        self.assertEqual((frameworks / "G.framework/G").read_bytes(), b"engine")
        self.assertTrue((frameworks / "F.framework/Versions/Current").is_symlink())

    def test_a_file_is_never_written_through_a_link(self):
        # The link comes first and leads out; the file after it would land outside.
        with self.assertRaises(SystemExit):
            self.unzip([
                ("app/out", "->../../../outside"),
                ("app/out/evil", b"evil"),
            ])
        self.nothing_outside()

    def test_a_link_out_is_refused(self):
        for target in ["../../../outside", "/tmp", "a/../../../..", "", "a//b", "./a",
                       "..\\..\\outside"]:
            with self.subTest(target=target):
                with self.assertRaises(SystemExit):
                    self.unzip([("app/x/link", "->" + target)])
                self.nothing_outside()
                self.tearDown()
                self.setUp()

    @unittest.skipIf(os.name == "nt", "the release is made on Linux or macOS; links a Mac "
                     "bundle holds do not resolve on Windows as they do there")
    def test_a_link_cannot_climb_out_through_another_link(self):
        # "deep" leads one folder down; a link inside it climbs from where it really is.
        with self.assertRaises(SystemExit):
            self.unzip([
                ("app/sub/", None),
                ("app/deep", "->sub"),
                ("app/deep/up", "->../../.."),
            ])
        self.nothing_outside()
        self.tearDown()
        self.setUp()
        self.unzip([
            ("app/sub/", None),
            ("app/deep", "->sub"),
            ("app/deep/up", "->../.."),
        ])
        self.assertTrue(os.path.samefile(self.dest / "app/sub/up", self.dest))

    def test_a_zip_with_backslashes_unpacks_its_folders(self):
        # As PowerShell 5's Compress-Archive writes them: backslashes between names, folders
        # ending with one, some marked as folders only by their MS-DOS attribute.
        archive = self.tmp / "app.zip"
        with zipfile.ZipFile(archive, "w") as z:
            for name, data, attr in [
                ("data\\", b"", 0x10),
                ("data\\flutter_assets\\", b"", 0x10),
                ("data\\flutter_assets\\fonts", b"", 0x10),
                ("data\\flutter_assets\\fonts\\a.ttf", b"font", 0x20),
                ("data\\app.so", b"so", 0x20),
                ("fogata.exe", b"exe", 0x20),
            ]:
                info = zipfile.ZipInfo(name)
                info.create_system = 0  # MS-DOS
                info.external_attr = attr
                z.writestr(info, data)
        release.unzip(archive, self.dest)
        self.assertEqual((self.dest / "data/app.so").read_bytes(), b"so")
        self.assertEqual((self.dest / "data/flutter_assets/fonts/a.ttf").read_bytes(), b"font")
        self.assertEqual((self.dest / "fogata.exe").read_bytes(), b"exe")
        self.nothing_outside()

    def test_names_that_climb_or_repeat_are_not_unpacked(self):
        self.unzip([("../evil", b"x"), ("/abs", b"x"), ("app/ok", b"ok")])
        self.assertEqual((self.dest / "app/ok").read_bytes(), b"ok")
        self.nothing_outside()
        with self.assertRaises(SystemExit):
            self.tearDown()
            self.setUp()
            self.unzip([("app/l", "->a"), ("app/l", "->b")])


class Builds(unittest.TestCase):
    def test_debug_and_profile_builds_are_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            app = pathlib.Path(tmp) / "bundle"
            (app / "lib").mkdir(parents=True)
            engine = app / "lib/libflutter_linux_gtk.so"
            engine.write_bytes(b"engine")
            release.refuse_debug_folder(app)
            engine.write_bytes(b"... Dart VM service ...")
            with self.assertRaises(SystemExit):
                release.refuse_debug_folder(app)
            engine.write_bytes(b"engine")
            (app / "data/flutter_assets").mkdir(parents=True)
            (app / "data/flutter_assets/kernel_blob.bin").write_bytes(b"")
            with self.assertRaises(SystemExit):
                release.refuse_debug_folder(app)
            # A Windows profile build too.
            win = pathlib.Path(tmp) / "Release"
            win.mkdir()
            (win / "flutter_windows.dll").write_bytes(b"x Dart VM service x")
            with self.assertRaises(SystemExit):
                release.refuse_debug_folder(win)
            (win / "flutter_windows.dll").write_bytes(b"x")
            release.refuse_debug_folder(win)
            # No engine at all.
            empty = pathlib.Path(tmp) / "empty"
            empty.mkdir()
            with self.assertRaises(SystemExit):
                release.refuse_debug_folder(empty)

    def test_a_debug_build_in_a_zip_with_backslashes_is_seen(self):
        public = release.load_public_release()
        names = ["fogata.exe", "flutter_windows.dll", "data\\flutter_assets\\kernel_blob.bin"]
        self.assertEqual(public.build_kind(names, lambda n: b"x"),
                         ("debug", "data\\flutter_assets\\kernel_blob.bin"))
        self.assertEqual(public.build_kind(["data\\app.so", "x\\flutter_windows.dll"],
                                           lambda n: b"Dart VM service"),
                         ("profile", "x\\flutter_windows.dll"))

    def test_the_windows_list_names_every_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            app = pathlib.Path(tmp) / "Release"
            (app / "data").mkdir(parents=True)
            (app / "fogata.exe").write_bytes(b"exe")
            (app / "data/app.so").write_bytes(b"so")
            listing = pathlib.Path(tmp) / "Fogata.sha256"
            release.write_windows_list(app, listing)
            self.assertEqual(listing.read_text(encoding="utf-8"), (
                f"{hashlib.sha256(b'so').hexdigest()}  data/app.so\n"
                f"{hashlib.sha256(b'exe').hexdigest()}  fogata.exe\n"
            ))

    def test_windows_binaries_must_carry_their_mitigations(self):
        base = release.PE_HIGH_ENTROPY_VA | release.PE_DYNAMIC_BASE | release.PE_NX_COMPAT
        full = base | release.PE_GUARD_CF
        ehcont = release.PE_GUARD_EH_CONTINUATION | 0x100
        self.assertEqual(release.pe_characteristics(pe(full, cet=True, guard=ehcont)),
                         (full, 1, ehcont))
        self.assertEqual(release.pe_characteristics(pe(full, cet=False)), (full, 0, 0))
        self.assertEqual(release.pe_characteristics(pe(full, pe32=True, guard=ehcont)),
                         (full, 0, ehcont))
        self.assertIsNone(release.pe_characteristics(b"MZ not a program" + bytes(100)))
        with tempfile.TemporaryDirectory() as tmp:
            app = pathlib.Path(tmp)
            good = {
                "fogata.exe": pe(full, cet=False, guard=ehcont),
                "fogata_ffi.dll": pe(full),
                # Compatible from its own build: allowed, it does not count.
                "libwebrtc.dll": pe(full, cet=True),
                "flutter_windows.dll": pe(base),
                "tray_manager_plugin.dll": pe(full, cet=False, guard=ehcont),
            }
            for name, data in good.items():
                (app / name).write_bytes(data)
            (app / "data").mkdir()
            (app / "data/app.so").write_bytes(b"not a Windows program")
            release.check_windows_hardening(app)
            # No debug directory at all says not compatible too.
            (app / "fogata.exe").write_bytes(pe(full, guard=ehcont))
            release.check_windows_hardening(app)
            (app / "fogata.exe").write_bytes(good["fogata.exe"])
            bad = [
                # Built with RUSTFLAGS in the environment: no Control Flow Guard.
                ("fogata_ffi.dll", pe(full & ~release.PE_GUARD_CF)),
                # The program made CET compatible: the decision is not lost silently.
                ("fogata.exe", pe(full, cet=True, guard=ehcont)),
                ("fogata.exe", pe(full, cet=False)),
                # A plugin is checked like the runner, whatever its name.
                ("tray_manager_plugin.dll", pe(full, cet=False)),
                ("tray_manager_plugin.dll", pe(full & ~release.PE_GUARD_CF, guard=ehcont)),
                ("libwebrtc.dll", pe(full & ~release.PE_DYNAMIC_BASE, cet=True)),
                ("flutter_windows.dll", pe(base & ~release.PE_NX_COMPAT)),
                # A library nobody named is held to everything.
                ("Other.DLL", pe(full)),
                ("data/other.exe", pe(base, guard=ehcont)),
                ("fake.dll", b"MZ not a program" + bytes(100)),
            ]
            for name, data in bad:
                with self.subTest(name=name):
                    path = app / name
                    path.write_bytes(data)
                    with self.assertRaises(SystemExit):
                        release.check_windows_hardening(app)
                    if name in good:
                        path.write_bytes(good[name])
                    else:
                        path.unlink()
            release.check_windows_hardening(app)
            for name in ("fogata.exe", "fogata_ffi.dll"):
                with self.subTest(missing=name):
                    (app / name).unlink()
                    with self.assertRaises(SystemExit):
                        release.check_windows_hardening(app)
                    (app / name).write_bytes(good[name])

    def test_linux_binaries_must_carry_their_hardening(self):
        self.assertEqual(release.elf_dynamic(elf()),
                         (True, True, ["$ORIGIN"], {"", "__stack_chk_fail", "memcpy", "$ORIGIN"},
                          []))
        # Read from the dynamic segment, as the loader does: the sections may be gone.
        self.assertEqual(release.elf_dynamic(elf(stripped=True, runpath="${ORIGIN}/lib",
                                                 needed=["libpulse.so.0", "libc.so.6"])),
                         (True, True, ["${ORIGIN}/lib"], {""}, ["libpulse.so.0", "libc.so.6"]))
        webrtc = ["libwebrtc.so", "libpipewire-0.3.so.0", "libpulse.so.0", "libc.so.6"]
        for flag in ("flags", "flags_1", "bind_now"):
            self.assertTrue(release.elf_dynamic(elf(bind_now=flag))[1], flag)
        self.assertFalse(release.elf_dynamic(elf(bind_now=None))[1])
        self.assertIsNone(release.elf_dynamic(b"\x7fELF" + bytes([1, 1]) + bytes(100)))
        self.assertIsNone(release.elf_dynamic(elf()[:200]))
        with tempfile.TemporaryDirectory() as tmp:
            bundle = pathlib.Path(tmp)
            (bundle / "lib").mkdir()
            (bundle / "data").mkdir()
            good = {
                "fogata": elf(runpath="$ORIGIN/lib"),
                "lib/libfogata_video_plugin.so": elf(bind_now="flags_1"),
                "lib/libflutter_webrtc_plugin.so": elf(needed=webrtc),
                "lib/liburl_launcher_linux_plugin.so": elf(bind_now="bind_now",
                                                           runpath="${ORIGIN}"),
                # Built elsewhere and stripped of its sections.
                "lib/libflutter_linux_gtk.so": elf(runpath=None, protected=False,
                                                   stripped=True),
                # Built elsewhere, without the stack protector's symbol: allowed.
                "lib/libwebrtc.so": elf(runpath=None, protected=False),
                "lib/libfogata_ffi.so": elf(runpath=None),
                # Dart's compiled code: data, not checked.
                "lib/libapp.so": elf(relro=False, bind_now=None, protected=False),
            }
            for name, data in good.items():
                (bundle / name).write_bytes(data)
            (bundle / "data/icudtl.dat").write_bytes(b"not a program")
            release.check_linux_hardening(bundle)
            bad = [
                # Built on a computer whose plugins kept their build folder.
                ("lib/libdesktop_drop_plugin.so", elf(runpath="/home/someone/app/build/plugins")),
                ("lib/libdesktop_drop_plugin.so", elf(runpath="$ORIGIN:/usr/local/lib")),
                ("lib/libdesktop_drop_plugin.so", elf(runpath="$ORIGINAL/lib")),
                # Ours, stripped: whether it was protected cannot be told, so it is refused.
                ("lib/libfogata_video_plugin.so", elf(stripped=True)),
                ("lib/libwebrtc.so", elf(runpath=None, rpath="/opt/webrtc", protected=False)),
                # Built with LDFLAGS or CFLAGS in the environment.
                ("fogata", elf(relro=False, runpath="$ORIGIN/lib")),
                ("fogata", elf(bind_now=None, runpath="$ORIGIN/lib")),
                ("fogata", elf(protected=False, runpath="$ORIGIN/lib")),
                ("lib/libfogata_video_plugin.so", elf(protected=False)),
                ("lib/libflutter_linux_gtk.so", elf(relro=False)),
                ("lib/fake.so", b"\x7fELF" + bytes([1, 1]) + bytes(100)),
                # Built where the PipeWire or the PulseAudio dev package was missing: the
                # plugin builds without screen capture under Wayland, screen sound and the
                # silent input. A library of the same name elsewhere does not count.
                ("lib/libflutter_webrtc_plugin.so",
                 elf(needed=[n for n in webrtc if n != "libpipewire-0.3.so.0"])),
                ("lib/libflutter_webrtc_plugin.so",
                 elf(needed=[n for n in webrtc if n != "libpulse.so.0"])),
                ("lib/libflutter_webrtc_plugin.so",
                 elf(needed=["libpipewire-0.3.so", "libpulse.so.0"])),
            ]
            for name, data in bad:
                with self.subTest(name=name):
                    path = bundle / name
                    path.write_bytes(data)
                    with self.assertRaises(SystemExit):
                        release.check_linux_hardening(bundle)
                    if name in good:
                        path.write_bytes(good[name])
                    else:
                        path.unlink()
            release.check_linux_hardening(bundle)
            # A bundle without the plugin has no screen capture at all.
            (bundle / "lib/libflutter_webrtc_plugin.so").unlink()
            with self.assertRaises(SystemExit):
                release.check_linux_hardening(bundle)

    def test_a_file_not_in_the_signed_list_fails_the_public_check(self):
        public = release.load_public_release()
        with tempfile.TemporaryDirectory() as tmp:
            folder = pathlib.Path(tmp)
            (folder / "Fogata-1-linux-x64.tar.gz").write_bytes(b"pkg")
            digest = hashlib.sha256(b"pkg").hexdigest()
            (folder / "SHA256SUMS").write_text(f"{digest}  Fogata-1-linux-x64.tar.gz\n")
            (folder / "SHA256SUMS.sig").write_text("signature")
            args = type(
                "Args", (), {"folder": folder, "signers": folder / "allowed", "prerelease": False}
            )()
            (folder / "allowed").write_text("fogata-release ssh-ed25519 AAAA\n")
            # The signature is taken as good here: what is checked is the rest.
            holds = public.signature_holds
            public.signature_holds = lambda path, signers, principal: True
            try:
                with self.assertRaises(SystemExit):  # "allowed" itself is not listed
                    public.verify_command(args)
                (folder / "allowed").rename(folder.parent / f"{folder.name}-allowed")
                args.signers = folder.parent / f"{folder.name}-allowed"
                public.verify_command(args)
                (folder / "Fogata-1-windows-x64.zip").write_bytes(b"not signed")
                with self.assertRaises(SystemExit):
                    public.verify_command(args)
            finally:
                public.signature_holds = holds
                (folder.parent / f"{folder.name}-allowed").unlink(missing_ok=True)

    @unittest.skipUnless(shutil.which("ssh-keygen"), "ssh-keygen is not installed")
    def test_a_key_of_the_beta_never_vouches_for_a_public_release(self):
        public = release.load_public_release()
        with tempfile.TemporaryDirectory() as tmp:
            tmp = pathlib.Path(tmp)
            keys = {}
            for name in ("public", "beta"):
                key = tmp / f"{name}-key"
                subprocess.run(
                    ["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", name, "-f", str(key)],
                    check=True,
                )
                keys[name] = key
            line = lambda principal, namespaces, name: (
                f'{principal} namespaces="{namespaces}" '
                + " ".join((tmp / f"{name}-key.pub").read_text().split()[:2])
                + "\n"
            )
            signers = tmp / "allowed_signers"
            signers.write_text(
                line(public.PRINCIPAL, "file,git", "public")
                + line(public.PRERELEASE_PRINCIPAL, "file", "beta")
            )
            folder = tmp / "drive"
            folder.mkdir()
            (folder / "Fogata-1-linux-x64.tar.gz").write_bytes(b"pkg")
            sums = folder / "SHA256SUMS"
            sums.write_text(f"{hashlib.sha256(b'pkg').hexdigest()}  Fogata-1-linux-x64.tar.gz\n")

            def args(prerelease):
                return type(
                    "Args", (), {"folder": folder, "signers": signers, "prerelease": prerelease}
                )()

            def sign_with(name):
                (folder / "SHA256SUMS.sig").unlink(missing_ok=True)
                subprocess.run(
                    ["ssh-keygen", "-q", "-Y", "sign", "-f", str(keys[name]), "-n", "file",
                     str(sums)],
                    check=True,
                    capture_output=True,
                )

            # Signed by the beta's key: a list of the beta's first installs, not a release.
            sign_with("beta")
            public.verify_command(args(prerelease=True))
            with self.assertRaises(SystemExit):
                public.verify_command(args(prerelease=False))
            self.assertFalse(public.signature_holds(sums, signers))
            # Signed by the key of public releases: a release, not a list of the beta.
            sign_with("public")
            public.verify_command(args(prerelease=False))
            with self.assertRaises(SystemExit):
                public.verify_command(args(prerelease=True))
            # A file with only the beta's line has no key to check a release with.
            signers.write_text(line(public.PRERELEASE_PRINCIPAL, "file", "beta"))
            with self.assertRaises(SystemExit):
                public.verify_command(args(prerelease=False))

    def test_the_readme_checks_the_list_as_signed_by_the_beta(self):
        public = release.load_public_release()
        command = (
            f"-I {public.PRERELEASE_PRINCIPAL} -n {public.NAMESPACE} -s SHA256SUMS.sig"
        )
        self.assertIn(command, release.README)
        self.assertNotIn(f"-I {public.PRINCIPAL} ", release.README)

    def test_the_macos_bundle_must_carry_this_build(self):
        import plistlib
        with tempfile.TemporaryDirectory() as tmp:
            app = pathlib.Path(tmp) / "Fogata.app"
            (app / "Contents").mkdir(parents=True)
            plist = app / "Contents/Info.plist"
            for info, good in [
                ({"CFBundleIdentifier": "dev.holypanda.fogata", "CFBundleVersion": "7"}, True),
                ({"CFBundleIdentifier": "dev.holypanda.fogata", "CFBundleVersion": "6"}, False),
                ({"CFBundleIdentifier": "dev.holypanda.fogata", "CFBundleVersion": "7.0"}, False),
                ({"CFBundleIdentifier": "dev.holypanda.fogata"}, False),
                ({"CFBundleIdentifier": "dev.holypanda.other", "CFBundleVersion": "7"}, False),
            ]:
                with self.subTest(info=info):
                    plist.write_bytes(plistlib.dumps(info))
                    if good:
                        release.check_macos_info(app, 7)
                    else:
                        with self.assertRaises(SystemExit):
                            release.check_macos_info(app, 7)
            plist.write_bytes(b"not a plist")
            with self.assertRaises(SystemExit):
                release.check_macos_info(app, 7)

    def test_the_macos_bundle_must_carry_its_icon(self):
        import plistlib
        with tempfile.TemporaryDirectory() as tmp:
            app = pathlib.Path(tmp) / "Fogata.app"
            resources = app / "Contents/Resources"
            resources.mkdir(parents=True)
            plist = app / "Contents/Info.plist"
            icns = b"icns" + bytes(32)
            for info, files, good in [
                # What an Xcode that does not read AppIcon.icon builds: the file named.
                ({"CFBundleIconFile": "Fogata"}, {"Fogata.icns": icns}, True),
                ({"CFBundleIconFile": "Fogata.icns"}, {"Fogata.icns": icns}, True),
                # What a newer Xcode builds from AppIcon.icon.
                ({"CFBundleIconFile": "AppIcon", "CFBundleIconName": "AppIcon"},
                 {"AppIcon.icns": icns, "Assets.car": b"car"}, True),
                ({"CFBundleIconName": "AppIcon"}, {"Assets.car": b"car"}, True),
                # As 0.1.0-beta.9 and beta.10 went out: no name, no file.
                ({}, {}, False),
                ({"CFBundleIconFile": ""}, {"Fogata.icns": icns}, False),
                ({"CFBundleIconFile": "Fogata"}, {}, False),
                ({"CFBundleIconFile": "Fogata"}, {"Fogata.icns": b"not one"}, False),
                ({"CFBundleIconName": "AppIcon"}, {}, False),
            ]:
                with self.subTest(info=info, files=sorted(files)):
                    for old in resources.iterdir():
                        old.unlink()
                    for name, data in files.items():
                        (resources / name).write_bytes(data)
                    plist.write_bytes(plistlib.dumps(info))
                    if good:
                        release.check_macos_icon(app)
                    else:
                        with self.assertRaises(SystemExit) as stop:
                            release.check_macos_icon(app)
                        self.assertIn("has no icon", str(stop.exception))

    def test_the_architectures_of_a_mac_program_are_read_from_its_header(self):
        self.assertEqual(release.macho_archs(macho("arm64")), {"arm64"})
        self.assertEqual(release.macho_archs(macho("x86_64")), {"x86_64"})
        self.assertEqual(release.macho_archs(macho("arm64", "x86_64")), {"arm64", "x86_64"})
        self.assertEqual(release.macho_archs(macho("x86_64", "arm64", fat64=True)),
                         {"arm64", "x86_64"})
        self.assertEqual(release.macho_archs(macho("arm64", 0x12)), {"arm64", "cpu-0x12"})
        # The 32-bit thin header too.
        self.assertEqual(release.macho_archs(b"\xce\xfa\xed\xfe" + (7).to_bytes(4, "little")),
                         {"cpu-0x7"})
        for other in [b"", b"\xcf\xfa\xed\xfe", b"\x7fELF" + bytes(60), b"MZ" + bytes(60),
                      # A Java class: the fat magic, then its version.
                      b"\xca\xfe\xba\xbe\x00\x00\x00\x41" + bytes(40),
                      # A fat header cut short.
                      macho("arm64", "x86_64")[:30],
                      b"\xca\xfe\xba\xbe" + bytes(4)]:
            with self.subTest(other=other[:8]):
                self.assertIsNone(release.macho_archs(other))

    def test_a_universal_mac_app_is_published_for_both_kinds_of_mac(self):
        with tempfile.TemporaryDirectory() as tmp:
            app = pathlib.Path(tmp) / "Fogata.app"
            main, updater = (app / name for name in release.MACOS_PROGRAMS)
            library = app / "Contents/Frameworks/fogata_ffi.framework/Versions/A/fogata_ffi"
            for path in (main, updater, library):
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(macho("arm64", "x86_64") + bytes(100))
            (app / "Contents/Resources").mkdir()
            (app / "Contents/Resources/AppIcon.icns").write_bytes(b"icns" + bytes(100))
            (app / "Contents/Frameworks/fogata_ffi.framework/fogata_ffi").symlink_to(
                "Versions/A/fogata_ffi")
            self.assertEqual(release.macos_archs(app), {"arm64", "x86_64"})
            # One package, under the platform each kind of Mac looks for.
            self.assertEqual(release.macos_platforms(release.macos_archs(app), None),
                             ("universal", ["macos-arm64", "macos-x64"]))
            with self.assertRaises(SystemExit):  # it is not for one Mac only
                release.macos_platforms(release.macos_archs(app), "arm64")
            # A library with one slice: the app runs on that Mac only.
            library.write_bytes(macho("arm64") + bytes(100))
            self.assertEqual(release.macos_archs(app), {"arm64"})
            with self.assertRaises(SystemExit):
                release.macos_platforms(release.macos_archs(app), None)
            self.assertEqual(release.macos_platforms({"arm64"}, "arm64"),
                             ("arm64", ["macos-arm64"]))
            with self.assertRaises(SystemExit):
                release.macos_platforms({"arm64"}, "x64")
            self.assertEqual(release.macos_platforms({"x86_64"}, "x64"), ("x64", ["macos-x64"]))
            # The updater, or Fogata itself, missing or not a Mac program.
            for path in (main, updater):
                with self.subTest(path=path.name):
                    kept = path.read_bytes()
                    path.write_bytes(b"#!/bin/sh\n")
                    with self.assertRaises(SystemExit):
                        release.macos_archs(app)
                    path.unlink()
                    with self.assertRaises(SystemExit):
                        release.macos_archs(app)
                    path.write_bytes(kept)

    def test_the_readme_names_the_macs_the_zip_is_for(self):
        for name, kind in [("universal", "Apple silicon and Intel"), ("arm64", "Apple silicon only")]:
            text = release.README.format(version="1", mac_name=name, mac_kind=kind)
            self.assertIn(f"macOS ({kind})", text)
            self.assertIn(f"Fogata-1-macos-{name}.zip", text)

    def test_the_flatpak_key_is_kept_apart_from_the_release_keys(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = pathlib.Path(tmp)
            release_dir = tmp / "fogata-release"
            release_dir.mkdir()
            (release_dir / "release-key").write_text("sealed")
            rescue_dir = tmp / "stick/fogata-rescue"
            rescue_dir.mkdir(parents=True)
            (rescue_dir / "rescue-key.pub").write_text("public")
            apart = tmp / "fogata-flatpak-key/gnupg"
            apart.mkdir(parents=True)
            key = release_dir / "release-key"
            release.check_flatpak_key_apart(apart, key)
            for beside in (release_dir / "gnupg", release_dir, rescue_dir / "gnupg"):
                with self.subTest(gpg_homedir=beside):
                    beside.mkdir(parents=True, exist_ok=True)
                    with self.assertRaises(SystemExit):
                        release.check_flatpak_key_apart(beside, key)
            # The release key given elsewhere, with nothing else beside the GnuPG home.
            other = tmp / "elsewhere/gnupg"
            other.mkdir(parents=True)
            with self.assertRaises(SystemExit):
                release.check_flatpak_key_apart(other, other / "release-key")

    def test_a_release_needs_both_keys(self):
        head = "pub const RELEASE_KEYS: &[ReleaseKey] = &["
        release_line = key_line("release", 1)
        rescue_line = key_line("rescue", 3)
        self.assertFalse(release.release_keys_named(head + "];"))
        self.assertFalse(release.release_keys_named(head + release_line + "];"))
        self.assertFalse(release.release_keys_named(head + rescue_line + "];"))
        self.assertTrue(release.release_keys_named(head + release_line + rescue_line + "];"))
        with self.assertRaises(SystemExit):
            release.release_keys_named("pub const RELEASE_KEYS: &[[u8; 32]] = &[];")
        # The source as it is now reads.
        release.release_keys_named()

    def test_the_keys_of_the_source_are_what_each_build_must_trust(self):
        head = "pub const RELEASE_KEYS: &[ReleaseKey] = &[\n"
        source = (head + "    " + key_line("release", 1) + "\n"
                  + "    // " + key_line("release", 9) + " (the old one)\n"
                  + "    /* " + key_line("rescue", 8) + " */\n"
                  + "    " + key_line("rescue", 3) + "\n];")
        keys = release.release_keys(source)
        self.assertEqual(keys, [("release", bytes(range(1, 33)).hex()),
                                ("rescue", bytes(range(3, 35)).hex())])
        self.assertEqual(release.expect_keys(keys), [
            "--expect-key", bytes(range(1, 33)).hex(),
            "--expect-rescue-key", bytes(range(3, 35)).hex(),
        ])
        # A key of the wrong length, or anything that is not a key, stops the release
        # rather than be left out of the check.
        for bad in ["ReleaseKey::release([0x01, 0x02]),",
                    key_line("release", 1).replace("0x01", "1"),
                    "ReleaseKey::release(KEY),",
                    key_line("release", 1) + " junk"]:
            with self.subTest(bad=bad), self.assertRaises(SystemExit):
                release.release_keys(head + bad + "\n];")
        self.assertEqual(release.release_keys(head + "];"), [])


def pe(characteristics, cet=None, pe32=False, guard=None):
    """A minimal PE file with these DllCharacteristics; when `cet` is given, a debug directory
    whose extended characteristics say CET compatible or not; when `guard` is, a load
    configuration with these GuardFlags."""
    def u16(v):
        return v.to_bytes(2, "little")

    def u32(v):
        return v.to_bytes(4, "little")

    optional_size = 96 + 16 * 8 if pe32 else 112 + 16 * 8
    header = 0x80
    table = header + 24 + optional_size
    raw = 0x400  # the one section, at RVA 0x1000
    directories = [(0, 0)] * 16
    if cet is not None:
        directories[6] = (0x1000, 28)
    flags_at = 0x58 if pe32 else 0x90
    if guard is not None:
        directories[10] = (0x1140, flags_at + 4)
    optional = bytearray(optional_size)
    optional[0:2] = u16(0x10B if pe32 else 0x20B)
    optional[70:72] = u16(characteristics)
    start = 96 if pe32 else 112
    optional[start - 4:start] = u32(16)
    for i, (rva, size) in enumerate(directories):
        optional[start + 8 * i:start + 8 * i + 8] = u32(rva) + u32(size)
    data = bytearray(raw + 0x200)
    data[0:2] = b"MZ"
    data[0x3C:0x40] = u32(header)
    data[header:header + 4] = b"PE\0\0"
    data[header + 6:header + 8] = u16(1)
    data[header + 20:header + 22] = u16(optional_size)
    data[header + 24:table] = optional
    section = u32(0x200) + u32(0x1000) + u32(0x200) + u32(raw)
    data[table + 8:table + 24] = section
    if cet is not None:
        entry = u32(0) * 3 + u32(20) + u32(4) + u32(0x1100) + u32(raw + 0x100)
        data[raw:raw + 28] = entry
        data[raw + 0x100:raw + 0x104] = u32(1 if cet else 0)
    if guard is not None:
        config = raw + 0x140
        data[config:config + 4] = u32(flags_at + 4)
        data[config + flags_at:config + flags_at + 4] = u32(guard)
    return bytes(data)


def key_line(role, first):
    """A line of RELEASE_KEYS for a key of `role` whose bytes count up from `first`."""
    return (f"ReleaseKey::{role}(["
            + ", ".join(f"0x{b:02x}" for b in range(first, first + 32)) + "]),")


@unittest.skipIf(os.name == "nt", "the Linux build runs on Linux")
class LinuxBuild(unittest.TestCase):
    """build_linux: the bundle comes from the commit, built in a worktree of its own."""

    def test_the_bundle_is_built_from_the_commit_and_not_from_the_checkout(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = pathlib.Path(tmp)
            repo, work, bin = tmp / "repo", tmp / "work", tmp / "bin"
            for folder in (repo, work, bin):
                folder.mkdir()
            env = dict(os.environ, GIT_AUTHOR_NAME="Bea", GIT_AUTHOR_EMAIL="bea@example.com",
                       GIT_COMMITTER_NAME="Bea", GIT_COMMITTER_EMAIL="bea@example.com",
                       GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")

            def git(*args):
                return subprocess.run(["git", "-C", str(repo), *args], env=env, check=True,
                                      capture_output=True, text=True).stdout.strip()

            git("init", "-q")
            (repo / "app").mkdir()
            (repo / "app/source.txt").write_text("committed\n")
            git("add", "-A")
            git("commit", "-q", "-m", "one")
            commit = git("rev-parse", "HEAD")
            # What this checkout holds on top of the commit, and an old build's leftovers.
            (repo / "app/source.txt").write_text("changed, not committed\n")
            (repo / "app/build/linux/x64/release/bundle").mkdir(parents=True)
            (repo / "app/build/linux/x64/release/bundle/old.so").write_text("old build\n")
            downloads = repo / "app/third_party/flutter_webrtc/third_party/downloads"
            downloads.mkdir(parents=True)
            (downloads / "libwebrtc.zip").write_text("zip\n")
            # A flutter that records how it was run and builds a bundle out of the app folder.
            flutter = bin / "flutter"
            flutter.write_text("#!/bin/sh\n"
                               "echo \"$* | $PWD | RUSTFLAGS=${RUSTFLAGS-unset} "
                               "CARGO_TARGET_DIR=${CARGO_TARGET_DIR-unset} CXXFLAGS=${CXXFLAGS-unset} "
                               "libwebrtc=$(cat third_party/flutter_webrtc/third_party/downloads/"
                               "libwebrtc.zip)\" >> \"$CALLS\"\n"
                               'if [ "$1" = build ]; then\n'
                               "  mkdir -p build/linux/x64/release/bundle/lib\n"
                               "  cp source.txt build/linux/x64/release/bundle/lib/lib.so\n"
                               "fi\n")
            flutter.chmod(0o755)
            calls = tmp / "calls"
            old = dict(os.environ)
            os.environ.update(PATH=f"{bin}:{old['PATH']}", CALLS=str(calls), RUSTFLAGS="-C opt-level=0",
                              CXXFLAGS="-O0", CARGO_TARGET_DIR=str(tmp / "mine"),
                              GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
            try:
                bundle = release.build_linux(commit, work, repo)
            finally:
                os.environ.clear()
                os.environ.update(old)
            self.assertEqual((bundle / "lib/lib.so").read_text(), "committed\n")
            self.assertFalse((bundle / "old.so").exists())
            lines = calls.read_text().splitlines()
            self.assertEqual(len(lines), 2)
            self.assertIn("pub get --offline", lines[0])
            self.assertIn("build linux --release", lines[1])
            for line in lines:
                self.assertIn(f"{work}/linux-tree/app", line)
                self.assertIn("RUSTFLAGS=unset", line)
                self.assertIn(f"CARGO_TARGET_DIR={work}/linux-target", line)
                self.assertIn("libwebrtc=zip", line)
            # Nothing is left behind but the bundle: no worktree, no target folder.
            self.assertEqual(sorted(p.name for p in work.iterdir()), ["linux-bundle"])
            self.assertNotIn("linux-tree", git("worktree", "list"))
            self.assertEqual((repo / "app/source.txt").read_text(), "changed, not committed\n")

    def test_a_build_that_fails_leaves_no_worktree(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = pathlib.Path(tmp)
            repo, work, bin = tmp / "repo", tmp / "work", tmp / "bin"
            for folder in (repo, work, bin):
                folder.mkdir()
            env = dict(os.environ, GIT_AUTHOR_NAME="Bea", GIT_AUTHOR_EMAIL="bea@example.com",
                       GIT_COMMITTER_NAME="Bea", GIT_COMMITTER_EMAIL="bea@example.com",
                       GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")

            def git(*args):
                return subprocess.run(["git", "-C", str(repo), *args], env=env, check=True,
                                      capture_output=True, text=True).stdout.strip()

            git("init", "-q")
            (repo / "app").mkdir()
            (repo / "app/source.txt").write_text("x\n")
            git("add", "-A")
            git("commit", "-q", "-m", "one")
            (bin / "flutter").write_text("#!/bin/sh\nexit 1\n")
            (bin / "flutter").chmod(0o755)
            old = dict(os.environ)
            os.environ.update(PATH=f"{bin}:{old['PATH']}", GIT_CONFIG_GLOBAL=os.devnull,
                              GIT_CONFIG_NOSYSTEM="1")
            try:
                with self.assertRaises(subprocess.CalledProcessError):
                    release.build_linux(git("rev-parse", "HEAD"), work, repo)
            finally:
                os.environ.clear()
                os.environ.update(old)
            self.assertNotIn("linux-tree", git("worktree", "list"))
            self.assertEqual(list(work.iterdir()), [])


class Checkout(unittest.TestCase):
    def test_a_release_is_made_from_a_commit_with_no_changes(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp)
            env = dict(os.environ, GIT_AUTHOR_NAME="Bea", GIT_AUTHOR_EMAIL="bea@example.com",
                       GIT_COMMITTER_NAME="Bea", GIT_COMMITTER_EMAIL="bea@example.com",
                       GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")

            def git(*args):
                return subprocess.run(["git", "-C", str(repo), *args], env=env, check=True,
                                      capture_output=True, text=True).stdout.strip()

            git("init", "-q")
            (repo / "lib.rs").write_text("one\n")
            git("add", "lib.rs")
            git("commit", "-q", "-m", "one")
            self.assertEqual(release.checked_out(repo), git("rev-parse", "HEAD"))
            # A file not kept by git does not count unless it is among the sources; a change
            # to one kept does.
            (repo / "notes.txt").write_text("notes\n")
            release.checked_out(repo)
            (repo / "app/lib").mkdir(parents=True)
            (repo / "app/lib/new.dart").write_text("new\n")
            with self.assertRaises(SystemExit):
                release.checked_out(repo)
            (repo / "app/lib/new.dart").unlink()
            (repo / "crates").mkdir()
            (repo / "crates/new.rs").write_text("new\n")
            with self.assertRaises(SystemExit):
                release.checked_out(repo)
            (repo / "crates/new.rs").unlink()
            release.checked_out(repo)
            (repo / "lib.rs").write_text("two\n")
            with self.assertRaises(SystemExit):
                release.checked_out(repo)
            git("add", "lib.rs")
            with self.assertRaises(SystemExit):
                release.checked_out(repo)


class Tested(unittest.TestCase):
    """A release only of a commit that passed CI and the test against the last release, as
    GitHub's runs or the records of this computer say."""

    COMMIT = "c" * 40

    def setUp(self):
        self.records = pathlib.Path(tempfile.mkdtemp(prefix="fogata-tested-test-"))
        # What gh answers: runs of each workflow, the jobs of each run; None: no gh.
        self.runs = {"ci.yml": [], "weekly.yml": []}
        self.jobs = {}
        self.calls = []
        # The releases GitHub lists, and the release tags of this checkout.
        self.releases = [
            {"tagName": "v0.1.0-beta.8", "isDraft": False, "publishedAt": "2026-12-07T10:00:00Z"},
            {"tagName": "v0.1.0-beta.7", "isDraft": False, "publishedAt": "2026-12-01T10:00:00Z"},
            {"tagName": "v0.1.0-beta.9", "isDraft": True, "publishedAt": None},
        ]
        self.saved_tags = release.local_tags
        release.local_tags = lambda repo=None: ["v0.1.0-beta.8", "v0.1.0-beta.7"]

    def tearDown(self):
        shutil.rmtree(self.records)
        release.local_tags = self.saved_tags

    def passed_against(self, tag="v0.1.0-beta.8", conclusion="success"):
        """The previous-release job of a weekly run, its test step run against `tag`."""
        return {"name": "previous-release", "conclusion": conclusion,
                "steps": [{"name": "Find the previous release", "conclusion": "success"},
                          {"name": f"This commit against {tag}", "conclusion": conclusion}]}

    def gh(self, *args):
        self.calls.append(args)
        if self.runs is None:
            return None
        if args[:2] == ("run", "list"):
            # Only what gh 2.46 has: --repo, --workflow, --limit, --json.
            self.assertEqual(args[args.index("--repo") + 1], "holypandadev/Fogata")
            self.assertEqual(args[args.index("--json") + 1], "databaseId,headSha,status,conclusion,event")
            self.assertNotIn("--commit", args)
            return self.runs[args[args.index("--workflow") + 1]]
        if args[:2] == ("run", "view"):
            self.assertEqual(args[args.index("--json") + 1], "jobs")
            return {"jobs": self.jobs.get(args[2], [])}
        if args[:2] == ("release", "list"):
            self.assertEqual(args[args.index("--json") + 1], "tagName,isDraft,publishedAt")
            return self.releases
        raise AssertionError(f"unexpected gh {args}")

    def run_of(self, number, status="completed", conclusion="success", commit=None):
        return {"databaseId": number, "headSha": commit or self.COMMIT, "status": status,
                "conclusion": conclusion}

    def record(self, name, *lines):
        (self.records / name).write_text("".join(f"{line}\n" for line in lines))

    def check(self, ci=True, previous=True):
        release.check_commit_tested(self.COMMIT, ci, previous, self.records, self.gh)

    def refused(self, says, **kwargs):
        with self.assertRaises(SystemExit) as stop:
            self.check(**kwargs)
        self.assertIn(says, str(stop.exception))

    def test_github_runs_that_passed_are_enough(self):
        self.runs["ci.yml"] = [self.run_of(9, commit="d" * 40), self.run_of(8, "in_progress", ""),
                               self.run_of(7)]
        # The weekly run as a whole failed (a fuzz finding); its previous-release job passed.
        self.runs["weekly.yml"] = [self.run_of(5, conclusion="failure")]
        self.jobs["5"] = [{"name": "fuzz", "conclusion": "failure"}, self.passed_against()]
        self.check()

    def test_a_pull_request_run_is_no_run_of_the_commit(self):
        # Audit 21-Dec, RT207: it builds the commit merged into the base.
        self.runs["weekly.yml"] = [self.run_of(5)]
        self.jobs["5"] = [self.passed_against()]
        self.runs["ci.yml"] = [{**self.run_of(7), "event": "pull_request"}]
        self.refused("tools/ci.sh has no record")
        self.runs["ci.yml"].append({**self.run_of(6), "event": "push"})
        self.check()

    def test_libwebrtc_built_again_the_same_is_asked_for(self):
        # Audit 21-Dec, RT204.
        runs = [self.run_of(3, conclusion="failure"), self.run_of(2, commit="e" * 40)]
        asked = []

        def same(old, new):
            asked.append((old, new))
            return old == "e" * 40

        ok, how = release.libwebrtc_rebuilt(self.COMMIT, lambda *_: runs, same)
        self.assertTrue(ok, how)
        self.assertEqual(asked, [("e" * 40, self.COMMIT)])
        self.assertFalse(
            release.libwebrtc_rebuilt(self.COMMIT, lambda *_: runs, lambda *_: False)[0])
        self.assertFalse(release.libwebrtc_rebuilt(self.COMMIT, lambda *_: None, same)[0])

    def test_only_a_test_against_the_last_release_counts(self):
        self.runs["ci.yml"] = [self.run_of(7)]
        self.runs["weekly.yml"] = [self.run_of(5)]
        # Run by hand against an older tag: it passed, and is not the test the gate asks.
        self.jobs["5"] = [self.passed_against("v0.1.0-beta.7")]
        self.refused("v0.1.0-beta.8")
        # A job with no step that names the tag (an older workflow) does not count either.
        self.jobs["5"] = [{"name": "previous-release", "conclusion": "success"}]
        self.refused("v0.1.0-beta.8")
        # Nor a record of this computer against another tag, or that names none.
        for tag in ("tag: v0.1.0-beta.7 (x)", "date: now"):
            self.record(f"{self.COMMIT}.previous-release", f"commit: {self.COMMIT}", tag,
                        "result: pass")
            self.refused("v0.1.0-beta.8")
        self.jobs["5"] = [self.passed_against()]
        self.check()

    def test_a_ci_run_that_failed_or_runs_still_is_refused_whatever_the_record_says(self):
        self.record(self.COMMIT, f"commit: {self.COMMIT}", "result: pass")
        self.record(f"{self.COMMIT}.previous-release", f"commit: {self.COMMIT}",
                    "tag: v0.1.0-beta.8 (x)", "result: pass")
        for state in [("completed", "failure"), ("in_progress", ""), ("completed", "cancelled")]:
            with self.subTest(state=state):
                self.runs["ci.yml"] = [self.run_of(7, *state)]
                self.refused("GitHub's CI has not passed")
        self.check(ci=False)

    def test_without_github_the_records_of_this_computer_decide(self):
        for runs in (None, {"ci.yml": [self.run_of(1, commit="d" * 40)], "weekly.yml": []}):
            with self.subTest(gh="offline" if runs is None else "no run of the commit"):
                self.runs = runs
                self.refused("tools/ci.sh has no record")
                self.record(self.COMMIT, f"commit: {self.COMMIT}", "result: incomplete")
                self.refused("tools/ci.sh has no record")
                # A record of another commit, copied under this name, is no record.
                self.record(self.COMMIT, f"commit: {'d' * 40}", "result: pass")
                self.refused("tools/ci.sh has no record")
                self.record(self.COMMIT, f"commit: {self.COMMIT}", "linux: pass",
                            "result: pass")
                self.refused("test against the last release")
                self.record(f"{self.COMMIT}.previous-release", f"commit: {self.COMMIT}",
                            "result: fail")
                self.refused("test against the last release")
                self.record(f"{self.COMMIT}.previous-release", f"commit: {self.COMMIT}",
                            "tag: v0.1.0-beta.8 (x)", "result: pass")
                self.check()
                for name in (self.COMMIT, f"{self.COMMIT}.previous-release"):
                    (self.records / name).unlink()

    def test_a_weekly_run_whose_previous_release_job_failed_does_not_count(self):
        self.runs["ci.yml"] = [self.run_of(7)]
        self.runs["weekly.yml"] = [self.run_of(5), self.run_of(4, "in_progress", "")]
        self.jobs["5"] = [self.passed_against(conclusion="failure")]
        self.jobs["4"] = [self.passed_against()]
        self.refused("--no-previous-check")
        # A run still going is not asked for its jobs.
        self.assertNotIn(("run", "view", "4"), [call[:3] for call in self.calls])

    def test_each_check_left_out_is_said_loudly(self):
        import contextlib
        import io
        said = io.StringIO()
        with contextlib.redirect_stderr(said):
            self.check(ci=False, previous=False)
        self.assertIn("--no-ci-check given: NOT CHECKED", said.getvalue())
        self.assertIn("--no-previous-check given: NOT CHECKED", said.getvalue())
        self.assertEqual(self.calls, [])

    def test_gh_missing_or_failing_is_no_answer(self):
        import unittest.mock
        with unittest.mock.patch.object(release.subprocess, "run",
                                        side_effect=FileNotFoundError("gh")):
            self.assertIsNone(release.ask_github("run", "list"))
        failed = subprocess.CompletedProcess(["gh"], 1, "", "not logged in")
        with unittest.mock.patch.object(release.subprocess, "run", return_value=failed):
            self.assertIsNone(release.ask_github("run", "list"))
        garbled = subprocess.CompletedProcess(["gh"], 0, "<html>", "")
        with unittest.mock.patch.object(release.subprocess, "run", return_value=garbled):
            self.assertIsNone(release.ask_github("run", "list"))

    def test_the_records_are_in_the_git_folder_all_worktrees_share(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp) / "repo"
            env = dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
            subprocess.run(["git", "init", "-q", str(repo)], check=True, env=env)
            self.assertEqual(release.records_folder(repo),
                             (repo / ".git/fogata-ci").resolve())


class WebrtcCurrent(unittest.TestCase):
    """The WebRTC pins against Chrome's Stable channel before a release: a late one
    refuses it, a warning does not, and chromiumdash out of reach refuses it too."""

    def check(self, findings):
        def found():
            if isinstance(findings, Exception):
                raise findings
            return findings
        with contextlib.redirect_stdout(io.StringIO()):
            release.check_webrtc_current(True, found)

    def test_only_a_late_move_or_no_answer_refuses_a_release(self):
        self.check([("Linux", "ok", "up to date"), ("Mac", "warning", "for 3 days")])
        for findings, says in [([("Windows", "error", "past the 7 days")], "past the 7 days"),
                               # Nothing could be compared (audit 21-Dec, RT203).
                               ([("Linux", "ok", "fine"), ("Mac", "unknown", "no commit")],
                                "no commit"),
                               (OSError("offline"), "cannot ask chromiumdash"),
                               # An answer missing a field (audit 21-Dec, RT105).
                               (TypeError("'NoneType' object is not subscriptable"),
                                "cannot ask chromiumdash")]:
            with self.subTest(says=says), self.assertRaises(SystemExit) as stop:
                self.check(findings)
            self.assertIn(says, str(stop.exception))
            self.assertIn("--no-webrtc-check", str(stop.exception))
        with contextlib.redirect_stderr(io.StringIO()) as said:
            release.check_webrtc_current(False, lambda: self.fail("asked"))
        self.assertIn("NOT CHECKED", said.getvalue())

    def test_the_check_is_tools_webrtc_check_stable(self):
        module = release.load_check_stable()
        self.assertTrue(callable(module.check))
        self.assertGreater(module.MOVE_MILESTONE_DAYS, module.MOVE_FIX_DAYS)


class SigningProgram(unittest.TestCase):
    def test_the_program_that_signs_must_be_built_from_the_commit(self):
        commit = "a" * 40
        with tempfile.TemporaryDirectory() as tmp:
            fogata = pathlib.Path(tmp) / "fogata"

            def holding(*markers):
                fogata.write_bytes(b"\x7fELF..." + b"".join(
                    b"\0fogata-commit-marker:" + m.encode() + b";\0" for m in markers)
                    # The prefix alone, as the pack command's search for it keeps it.
                    + b"fogata-commit-marker:\0")

            holding(commit)
            release.check_cli_commit(fogata, commit)
            for markers in [("b" * 40,), (commit + "+dirty",), ("unknown",), (),
                            (commit, "b" * 40)]:
                with self.subTest(markers=markers):
                    holding(*markers)
                    with self.assertRaises(SystemExit) as stopped:
                        release.check_cli_commit(fogata, commit)
                    self.assertIn("cargo build --release -p fogata", str(stopped.exception))


class FlatpakPermissions(unittest.TestCase):
    """What tools/beta/flatpak.sh lets the Flatpak reach, pinned: a permission added, dropped
    or widened (all of a filesystem, --device=all, the keychain's org.freedesktop.secrets)
    must change this list too, deliberately, with its reason in flatpak.sh."""

    PERMISSIONS = [
        "--command=fogata",
        "--share=network",
        "--socket=wayland",
        "--socket=fallback-x11",
        "--device=dri",
        "--socket=pulseaudio",
        "--filesystem=xdg-run/pipewire-0",
        "--filesystem=xdg-download",
        "--talk-name=org.kde.StatusNotifierWatcher",
        "--talk-name=org.gnome.Mutter.IdleMonitor",
    ]

    def setUp(self):
        text = (HERE / "flatpak.sh").read_text()
        # The script's commands, its comments left out.
        self.code = [line for line in text.splitlines() if not line.lstrip().startswith("#")]

    def build_finish(self):
        """The arguments of each `flatpak build-finish` in the script, its lines joined."""
        calls = []
        lines = iter(self.code)
        for line in lines:
            if "flatpak build-finish" not in line:
                continue
            command = line
            while command.rstrip().endswith("\\"):
                command = command.rstrip()[:-1] + " " + next(lines)
            calls.append(command.split(">")[0].split()[3:])  # after `flatpak build-finish "$build"`
        return calls

    def test_the_permissions_are_the_ones_reviewed(self):
        self.assertEqual(self.build_finish(), [self.PERMISSIONS])

    def test_nothing_else_grants_a_permission(self):
        # No `flatpak override`, no metadata written by hand, no permission option outside
        # build-finish.
        finish = False
        for line in self.code:
            finish = finish or "flatpak build-finish" in line
            if finish:
                finish = line.rstrip().endswith("\\")
                continue
            with self.subTest(line=line):
                self.assertNotIn("flatpak override", line)
                self.assertNotRegex(line, r"--(share|socket|device|filesystem|talk-name|"
                                          r"own-name|system-talk-name|allow|env|persist)=")
                self.assertNotIn("[Context]", line)

    def test_the_runtime_is_the_one_reviewed(self):
        # Moving to another runtime (the old one's end of life) is a release decision: the
        # libraries the bundle finds there change.
        text = (HERE / "flatpak.sh").read_text()
        self.assertIn("\nRUNTIME=org.freedesktop.Platform\n", text)
        self.assertIn("\nRUNTIME_VERSION=26.08\n", text)


def thin_macho(code, signature=None, cpu=0x0100000C, pad=0):
    """A thin 64-bit Mach-O file as the linker and codesign lay it out: the header, the
    __LINKEDIT segment's load command, room for one more, then `code`. With `signature`,
    codesign's work: a last load command LC_CODE_SIGNATURE in that room, the code padded with
    `pad` zero bytes, the signature after it, and __LINKEDIT grown over it."""
    signed = signature is not None
    offset = 32 + 72 + 16 + len(code) + (pad if signed else 0)
    linkedit_size = len(code) + (pad + len(signature) if signed else 0)
    segment = ((0x19).to_bytes(4, "little") + (72).to_bytes(4, "little")
               + b"__LINKEDIT".ljust(16, b"\0") + (0x4000).to_bytes(8, "little")
               + (linkedit_size + 0x1000).to_bytes(8, "little") + (120).to_bytes(8, "little")
               + linkedit_size.to_bytes(8, "little") + bytes(16))
    commands = segment + ((0x1D).to_bytes(4, "little") + (16).to_bytes(4, "little")
                          + offset.to_bytes(4, "little") + len(signature).to_bytes(4, "little")
                          if signed else bytes(16))
    header = (b"\xcf\xfa\xed\xfe" + cpu.to_bytes(4, "little") + bytes(4)
              + (6).to_bytes(4, "little") + (2 if signed else 1).to_bytes(4, "little")
              + (88 if signed else 72).to_bytes(4, "little") + bytes(8))
    data = header + commands + code
    return data + (bytes(pad) + signature if signed else b"")


def fat_macho(*slices, gap=0):
    """A universal file of the thin `slices`, each at its own 4 KB boundary (`gap` more
    pages apart, as a signature that grew one would push them)."""
    entries, body, at = b"", b"", 0x1000
    for piece in slices:
        entries += (piece[4:8][::-1] + piece[8:12][::-1] + at.to_bytes(4, "big")
                    + len(piece).to_bytes(4, "big") + (12).to_bytes(4, "big"))
        body += piece.ljust(-(-len(piece) // 0x1000) * 0x1000 + gap * 0x1000, b"\0")
        at += -(-len(piece) // 0x1000) * 0x1000 + gap * 0x1000
    header = b"\xca\xfe\xba\xbe" + len(slices).to_bytes(4, "big") + entries
    return header.ljust(0x1000, b"\0") + body


class AttestedBuilds(unittest.TestCase):
    """--ci-builds: what release.py ships must be what GitHub built and attested (fetched by
    tools/beta/ci_builds.py), the Mac app but for the signatures it gets here."""

    CODE = b"\x90" * 200 + b"fogata-commit-marker:" + b"a" * 40 + b";"

    def setUp(self):
        self.tmp = pathlib.Path(tempfile.mkdtemp(prefix="fogata-attested-test-"))

    def tearDown(self):
        shutil.rmtree(self.tmp)

    def test_a_signature_added_or_replaced_leaves_the_same_code(self):
        unsigned = thin_macho(self.CODE)
        adhoc = thin_macho(self.CODE, signature=b"adhoc" * 10, pad=8)
        developer = thin_macho(self.CODE, signature=b"team-signature" * 40, pad=8)
        self.assertNotEqual(adhoc, developer)
        for a, b in [(unsigned, adhoc), (adhoc, developer), (unsigned, developer)]:
            self.assertTrue(release.same_code(a, b))
            self.assertTrue(release.same_code(b, a))
        # Universal, with the slices moved by a grown signature.
        intel = 0x01000007
        fat_unsigned = fat_macho(unsigned, thin_macho(self.CODE, cpu=intel))
        fat_signed = fat_macho(developer, thin_macho(self.CODE, b"x" * 5000, cpu=intel, pad=4),
                               gap=1)
        self.assertTrue(release.same_code(fat_unsigned, fat_signed))

    def test_other_code_is_never_the_same(self):
        developer = thin_macho(self.CODE, signature=b"team-signature" * 40, pad=8)
        changed = self.CODE.replace(b"a" * 40, b"b" * 40)
        self.assertFalse(release.same_code(thin_macho(changed), developer))
        self.assertFalse(release.same_code(thin_macho(self.CODE + b"more"), developer))
        # Code hidden where the padding before the signature goes.
        self.assertFalse(release.same_code(
            thin_macho(self.CODE), thin_macho(self.CODE, signature=b"s" * 40, pad=8)[:-48]
            + b"\x01" + bytes(7) + b"s" * 40))
        # Another architecture, or one slice missing from a universal file.
        intel = 0x01000007
        self.assertFalse(release.same_code(thin_macho(self.CODE), thin_macho(self.CODE, cpu=intel)))
        both = fat_macho(thin_macho(self.CODE), thin_macho(self.CODE, cpu=intel))
        self.assertFalse(release.same_code(both, fat_macho(thin_macho(self.CODE))))
        # Not Mach-O: byte for byte.
        self.assertTrue(release.same_code(b"plist", b"plist"))
        self.assertFalse(release.same_code(b"plist", b"plisT"))
        # A signature that is not the last load command is not codesign's.
        odd = bytearray(developer)
        odd[20:24] = (104).to_bytes(4, "little")  # one more command's room after it
        self.assertFalse(release.same_code(thin_macho(self.CODE), bytes(odd)))

    def folder(self, name, files):
        """A folder of `files`: path -> bytes, ("x", bytes) for an executable file, "->target"
        for a link."""
        root = self.tmp / name
        for path, data in files.items():
            target = root / path
            target.parent.mkdir(parents=True, exist_ok=True)
            if isinstance(data, str):
                os.symlink(data[2:], target)
            elif isinstance(data, tuple):
                target.write_bytes(data[1])
                target.chmod(0o755)
            else:
                target.write_bytes(data)
        return root

    def test_a_bundle_must_be_the_attested_one_file_for_file(self):
        files = {"fogata": ("x", b"program"), "lib/libapp.so": b"app",
                 "lib/libflutter.so": "->libapp.so", "data/icudtl.dat": b"icu"}
        attested = self.folder("attested", files)
        release.check_same_build(attested, self.folder("same", files), "Linux bundle")
        changes = [{"lib/extra.so": b"more"}, {"lib/libapp.so": b"other"},
                   {"lib/libflutter.so": "->../elsewhere.so"}]
        if os.name != "nt":
            # No longer executable. Windows, where these tests run too, keeps no such bit;
            # the release is made on Linux.
            changes.append({"fogata": b"program"})
        for change in changes:
            with self.subTest(change=change):
                given = self.folder(f"given{len(list(self.tmp.iterdir()))}", {**files, **change})
                with self.assertRaises(SystemExit) as stop:
                    release.check_same_build(attested, given, "Linux bundle")
                self.assertIn("not the one GitHub built and attested", str(stop.exception))
        missing = dict(files)
        del missing["data/icudtl.dat"]
        with self.assertRaises(SystemExit):
            release.check_same_build(attested, self.folder("missing", missing), "Linux bundle")

    def test_a_mac_app_may_differ_by_its_signatures_only(self):
        code = thin_macho(self.CODE, signature=b"adhoc", pad=8)
        app = {"Contents/MacOS/Fogata": ("x", code), "Contents/Info.plist": b"<plist/>",
               "Contents/_CodeSignature/CodeResources": b"adhoc seal",
               # The updater, which the build left unsealed (beta.8's was so).
               "Contents/Library/Helpers/U.app/Contents/Info.plist": b"<plist/>"}
        attested = self.folder("attested/Fogata.app", app)
        signed = self.folder("signed/Fogata.app", {
            **app, "Contents/MacOS/Fogata": ("x", thin_macho(self.CODE, b"developer" * 9, pad=8)),
            "Contents/_CodeSignature/CodeResources": b"developer seal",
            "Contents/Library/Helpers/U.app/Contents/_CodeSignature/CodeResources": b"new"})
        release.check_same_build(attested, signed, "macOS app", signed=True)
        # Byte for byte, as the other systems are compared, it is not the same.
        with self.assertRaises(SystemExit):
            release.check_same_build(attested, signed, "macOS app")
        other = self.folder("other/Fogata.app", {
            **app, "Contents/MacOS/Fogata": ("x", thin_macho(b"other code", b"developer", pad=8))})
        with self.assertRaises(SystemExit):
            release.check_same_build(attested, other, "macOS app", signed=True)
        plist = self.folder("plist/Fogata.app", {**app, "Contents/Info.plist": b"<plist>x"})
        with self.assertRaises(SystemExit):
            release.check_same_build(attested, plist, "macOS app", signed=True)

    def test_the_attested_zips_must_be_those_the_run_listed(self):
        folder = self.tmp / "ci-builds"
        (folder / "attested").mkdir(parents=True)
        zips = {}
        for system, name in release.CI_BUILDS.items():
            zips[system] = folder / "attested" / name
            zips[system].write_bytes(name.encode())
        (folder / "SHA256SUMS").write_text("".join(
            f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n"
            for path in zips.values()))
        self.assertEqual(release.read_ci_builds(folder, ["linux", "macos"]),
                         {"linux": zips["linux"], "macos": zips["macos"]})
        zips["windows"].write_bytes(b"changed since")
        with self.assertRaises(SystemExit) as stop:
            release.read_ci_builds(folder, ["windows"])
        self.assertIn("not the", str(stop.exception))
        zips["linux"].unlink()
        with self.assertRaises(SystemExit):
            release.read_ci_builds(folder, ["linux"])
        with self.assertRaises(SystemExit):
            release.read_ci_builds(self.tmp, ["macos"])  # no SHA256SUMS
        # Kept for the release, under names apart from drive/'s.
        (folder / "toolchain-macos.txt").write_text("xcode\n")
        release.keep_ci_builds(folder, {"macos": zips["macos"]}, self.tmp / "out")
        self.assertEqual(sorted(p.name for p in (self.tmp / "out").iterdir()),
                         ["Fogata-macos-unsigned.zip", "SHA256SUMS.attested",
                          "toolchain-macos.txt"])

    def test_builds_come_from_ci_unless_said_otherwise(self):
        with self.assertRaises(SystemExit) as stop:
            release.check_ci_builds_given(None, False, False, ["linux"])
        self.assertIn("--no-ci-builds", str(stop.exception))
        with self.assertRaises(SystemExit):
            release.check_ci_builds_given(self.tmp, True, False, ["linux"])
        with self.assertRaises(SystemExit) as stop:
            release.check_ci_builds_given(self.tmp, False, True, [])
        self.assertIn("--build-linux", str(stop.exception))
        self.assertEqual(release.check_ci_builds_given(None, True, True, ["windows"]), {})


def main():
    """unittest.main, except that a test skipped where it can run fails the run. Only Windows
    skips (links of a Mac bundle, the Linux build): a Linux or macOS computer without
    ssh-keygen must not pass the signature tests in silence, as a skip does."""
    result = unittest.main(exit=False).result
    if os.name != "nt" and result.skipped:
        for test, reason in result.skipped:
            print(f"skipped where it must run: {test.id()} ({reason})", file=sys.stderr)
        sys.exit(1)
    sys.exit(0 if result.wasSuccessful() else 1)


if __name__ == "__main__":
    main()
