#!/usr/bin/env python3
"""Build, relocate, ad hoc sign and optionally install the arm64 macOS app."""

import argparse
from dataclasses import dataclass, field
import json
import os
from pathlib import Path
import platform
import plistlib
import re
import shutil
import stat
import subprocess
import sys
import tempfile


ROOT = Path(__file__).resolve().parents[1]
TARGET = "aarch64-apple-darwin"
DEPLOYMENT_FLOOR = "15.0"
APPLE_PATHS = ("/usr/lib/", "/System/Library/")
LOAD_DYLIBS = {
    "LC_LOAD_DYLIB",
    "LC_LOAD_WEAK_DYLIB",
    "LC_REEXPORT_DYLIB",
    "LC_LOAD_UPWARD_DYLIB",
    "LC_LAZY_LOAD_DYLIB",
}


def version(value):
    if not re.fullmatch(r"[0-9]+\.[0-9]+(?:\.[0-9]+)?", value):
        raise ValueError(f"Expected a macOS version such as 15.0, got {value!r}")
    parts = tuple(map(int, value.split(".")))
    return (*parts, 0)[:3]


def cmd(*args, capture=False, env=None):
    return subprocess.run(
        args, check=True, stdout=subprocess.PIPE if capture else None,
        text=True, cwd=ROOT, env=env,
    ).stdout


@dataclass
class MachO:
    minimum: str = ""
    dylib_id: str = ""
    dependencies: list = field(default_factory=list)
    rpaths: list = field(default_factory=list)


def inspect(path):
    image = MachO()
    platform_id = None
    load = None
    for line in cmd("otool", "-arch", "arm64", "-l", path, capture=True).splitlines():
        key, _, value = line.strip().partition(" ")
        value = value.strip()
        if key == "cmd":
            load = value
        elif key in ("name", "path"):
            value = re.sub(r" \(offset \d+\)$", "", value)
            if load in LOAD_DYLIBS and key == "name":
                image.dependencies.append(value)
            elif load == "LC_ID_DYLIB" and key == "name":
                image.dylib_id = value
            elif load == "LC_RPATH" and key == "path":
                image.rpaths.append(value)
        elif key == "platform" and load == "LC_BUILD_VERSION":
            platform_id = value
        elif (key, load) in (("minos", "LC_BUILD_VERSION"), ("version", "LC_VERSION_MIN_MACOSX")):
            image.minimum = value
    if not image.minimum or platform_id not in (None, "1", "macos", "MACOS"):
        raise ValueError(f"{path} lacks an arm64 macOS deployment target")
    return image


def expand(path, owner, executable):
    for token, directory in (("@loader_path/", owner.parent),
                             ("@executable_path/", executable.parent)):
        if path.startswith(token):
            return directory / path[len(token):]
    return Path(path) if path.startswith("/") else None


def resolve(dependency, owner, executable, search_paths):
    if dependency.startswith("@rpath/"):
        name = dependency.removeprefix("@rpath/")
        candidates = [directory / name for directory in search_paths]
    else:
        candidates = [expand(dependency, owner, executable)]
    for path in candidates:
        if path is not None and path.is_file():
            return path
    raise ValueError(f"Cannot resolve {dependency!r} loaded by {owner}")


def collect(executable, floor):
    graph = {}
    names = {}
    pending = [(executable, ())]
    while pending:
        owner, inherited = pending.pop()
        source = owner.resolve(strict=True)
        if source in graph:
            continue
        image = inspect(source)
        if version(image.minimum) > version(floor):
            raise ValueError(
                f"{source} requires macOS {image.minimum}, above requested {floor}. "
                "Use compatible native libraries, or pass --deployment-target for a newer local build."
            )
        search_paths = tuple(
            directory for rpath in image.rpaths
            if (directory := expand(rpath, owner, executable)) is not None
        ) + inherited
        edges = {}
        for dependency in image.dependencies:
            if dependency.startswith(APPLE_PATHS):
                continue
            path = resolve(dependency, owner, executable, search_paths)
            native = path.resolve(strict=True)
            if names.setdefault(native.name, native) != native:
                raise ValueError(f"Conflicting dylib basenames: {native}, {names[native.name]}")
            edges[dependency] = native.name
            pending.append((path, search_paths))
        graph[source] = (image, edges)
    if not any(path.name.startswith("libpq.") for path in names.values()):
        raise ValueError("The executable does not depend on dynamic libpq")
    return graph


def arm64_copy(source, destination):
    archs = cmd("lipo", "-archs", source, capture=True).split()
    if archs == ["arm64"]:
        shutil.copyfile(source, destination)
    elif "arm64" in archs:
        cmd("lipo", source, "-thin", "arm64", "-output", destination)
    else:
        raise ValueError(f"No arm64 Mach-O slice in {source}")
    destination.chmod(stat.S_IMODE(source.stat().st_mode) | stat.S_IWUSR)


def relocate(graph, executable, bundle):
    contents = bundle / "Contents"
    frameworks = contents / "Frameworks"
    frameworks.mkdir(parents=True)
    (contents / "MacOS").mkdir()
    bundled = []
    for source, (image, edges) in graph.items():
        is_executable = source == executable.resolve()
        destination = contents / "MacOS" / executable.name if is_executable else frameworks / source.name
        arm64_copy(source, destination)
        prefix = "@loader_path/../Frameworks/" if is_executable else "@loader_path/"
        options = [arg for path in dict.fromkeys(image.rpaths) for arg in ("-delete_rpath", path)]
        if not is_executable:
            if not image.dylib_id:
                raise ValueError(f"Expected a dylib: {source}")
            options += ["-id", f"@loader_path/{source.name}"]
        for old, name in edges.items():
            options += ["-change", old, prefix + name]
        if options:
            cmd("install_name_tool", *options, destination)
        rewritten = inspect(destination)
        expected = [prefix + edges[path] if path in edges else path for path in image.dependencies]
        if (rewritten.dependencies != expected or rewritten.rpaths
                or (not is_executable and rewritten.dylib_id != f"@loader_path/{source.name}")):
            raise ValueError(f"Unexpected rewritten Mach-O paths in {destination}")
        if not is_executable:
            bundled.append(destination)
    return bundled


def verify(bundle, expected_version):
    with (bundle / "Contents/Info.plist").open("rb") as file:
        info = plistlib.load(file)
    for key in ("CFBundleVersion", "CFBundleShortVersionString"):
        if info.get(key) != expected_version:
            raise ValueError(f"{bundle}: expected {key} {expected_version}, got {info.get(key)!r}")
    cmd("codesign", "--verify", "--deep", "--strict", bundle)


def publish(staged, destination, expected_version):
    if destination.is_symlink() or (destination.exists() and not destination.is_dir()):
        raise ValueError(f"Refusing to replace non-bundle destination: {destination}")
    if destination.exists():
        with (destination / "Contents/Info.plist").open("rb") as file:
            if plistlib.load(file).get("CFBundleIdentifier") != "local.pgui.app":
                raise ValueError(f"Refusing to replace a different app at {destination}")
    temp = Path(tempfile.mkdtemp(prefix=".pgui-install-", dir=destination.parent))
    candidate = temp / destination.name
    backup = temp / "previous.app"
    keep_backup = False
    try:
        shutil.copytree(staged, candidate, symlinks=True)
        verify(candidate, expected_version)
        if destination.exists():
            destination.rename(backup)
            keep_backup = True
        try:
            candidate.rename(destination)
            verify(destination, expected_version)
        except Exception:
            if destination.exists():
                destination.rename(candidate)
            if backup.exists():
                backup.rename(destination)
            keep_backup = False
            raise
        keep_backup = False
    finally:
        if keep_backup:
            print(f"Previous bundle preserved at {backup}", file=sys.stderr)
        else:
            shutil.rmtree(temp)


def package(args):
    if platform.system() != "Darwin" or platform.machine() != "arm64":
        raise ValueError("Packaging requires a native arm64 macOS host")
    floor = args.deployment_target
    if version(floor) < version(DEPLOYMENT_FLOOR):
        raise ValueError(f"The minimum selectable target is macOS {DEPLOYMENT_FLOOR}")

    libpq = Path(os.environ.get("PGUI_LIBPQ_PREFIX") or
                 cmd("brew", "--prefix", "libpq", capture=True).strip()).expanduser().resolve()
    if not (libpq / "lib/libpq.dylib").is_file() or not (libpq / "bin/pg_config").is_file():
        raise ValueError(f"Install Homebrew libpq or set PGUI_LIBPQ_PREFIX to a compatible prefix: {libpq}")
    pq_image = inspect(libpq / "lib/libpq.dylib")
    if version(pq_image.minimum) > version(floor):
        raise ValueError(
            f"{libpq}/lib/libpq.dylib requires macOS {pq_image.minimum}, above requested {floor}. "
            "Use compatible native libraries, or pass --deployment-target for a newer local build."
        )
    env = os.environ.copy()
    env.update(MACOSX_DEPLOYMENT_TARGET=floor, PQ_LIB_DIR=str(libpq / "lib"),
               PG_CONFIG_AARCH64_APPLE_DARWIN=str(libpq / "bin/pg_config"))
    env.pop("PQ_LIB_STATIC", None)
    env.pop("PQ_LIB_STATIC_AARCH64_APPLE_DARWIN", None)
    env.pop("DYLD_LIBRARY_PATH", None)
    for key in ("DYLD_FALLBACK_LIBRARY_PATH", "DYLD_FRAMEWORK_PATH", "DYLD_INSERT_LIBRARIES"):
        env.pop(key, None)

    data = json.loads(cmd("cargo", "metadata", "--locked", "--format-version", "1",
                          "--no-deps", capture=True, env=env))
    project = next(project for project in data["packages"]
                   if Path(project["manifest_path"]) == ROOT / "Cargo.toml")
    name, app_version = project["name"], project["version"]
    if name != "pgui" or not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", app_version):
        raise ValueError(f"Expected Cargo package pgui with x.y.z version, got {name} {app_version}")
    build = cmd("cargo", "build", "--locked", "--release", "--target", TARGET, "--bin", name,
                "--message-format=json-render-diagnostics", capture=True, env=env)
    executable = None
    for line in build.splitlines():
        artifact = json.loads(line)
        if (artifact.get("reason") == "compiler-artifact" and artifact.get("executable")
                and artifact["package_id"] == project["id"] and artifact["target"]["name"] == name):
            executable = Path(artifact["executable"]).resolve(strict=True)
    if executable is None:
        raise ValueError("Cargo did not report the built executable")
    graph = collect(executable, floor)

    output = ROOT / "dist"
    output.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix=".pgui-package-", dir=output) as temp:
        bundle = Path(temp) / "pgui.app"
        bundled = relocate(graph, executable, bundle)
        with (bundle / "Contents/Info.plist").open("wb") as file:
            plistlib.dump({
                "CFBundleDevelopmentRegion": "en",
                "CFBundleExecutable": name,
                "CFBundleIdentifier": "local.pgui.app",
                "CFBundleInfoDictionaryVersion": "6.0",
                "CFBundleName": name,
                "CFBundlePackageType": "APPL",
                "CFBundleShortVersionString": app_version,
                "CFBundleVersion": app_version,
                "LSMinimumSystemVersion": floor,
                "NSHighResolutionCapable": True,
            }, file)
        for dylib in bundled:
            cmd("codesign", "--force", "--sign", "-", dylib)
        cmd("codesign", "--force", "--sign", "-", bundle)
        verify(bundle, app_version)
        published = output / bundle.name
        publish(bundle, published, app_version)
        print(f"Packaged {published} · {app_version} · arm64 · macOS {floor}+")
        if args.install:
            applications = Path.home() / "Applications"
            applications.mkdir(exist_ok=True)
            installed = applications / bundle.name
            publish(bundle, installed, app_version)
            print(f"Installed and verified {installed} · {app_version}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--install", action="store_true", help="reinstall into ~/Applications")
    parser.add_argument("--deployment-target", default=DEPLOYMENT_FLOOR,
                        help="requested Mach-O/plist minimum (default: %(default)s)")
    try:
        package(parser.parse_args())
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        print(f"pgui package: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
