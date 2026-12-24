"""Нативный движок tgwsproxy (Rust cdylib) для TG-Proxy 1.3.0.

Зеркально Kotlin-обёртке ``app/.../service/NativeProxy.kt`` — одни и те же
экспорты, одни и те же семантики вызовов, только на Python + ctypes.
Используется на всех трёх хостах: Android, Linux, Windows.

API (функции движка, экспортируемые через extern "C"):
    StartProxy(host, port, dc_ips, secret, verbose) -> int
    StopProxy() -> int
    NotifyNetworkChanged()
    SetLogVerbose(verbose)
    SetPoolSize(size)
    SetBufferSizeKb(kb)
    SetSecret(secret)
    SetCfProxyConfig(enabled, priority, user_domain)
    SetCfWorkerDomains(domains)
    SetCfProxyCacheDir(cache_dir)
    SetFakeTlsDomain(domain)
    SetDisableSecure(v)
    SetForceTestDc(v)
    SetProxyProtocol(v)
    SetH2Enabled(v)
    GetSecretWithPrefix() -> str | None
    GetStats() -> str | None
    FreeString(ptr)
"""

from __future__ import annotations

import ctypes
import os
import sys
from pathlib import Path

# ---------------------------------------------------------------------------
# Путь к нативной библиотеке
# ---------------------------------------------------------------------------

_REPO_ROOT = Path(__file__).resolve().parent.parent
_NATIVE_DIR = _REPO_ROOT / "dist" / "native"


def _candidate_dirs() -> list[Path]:
    """Кандидаты: обычный репозиторий и распакованный PyInstaller onefile."""
    meipass = getattr(sys, "_MEIPASS", None)
    dirs = [_NATIVE_DIR]
    if meipass:
        dirs.append(Path(meipass) / "dist" / "native")
    return dirs


def _resolve_lib_path() -> Path:
    """Возвращает путь к платформенно-зависимому нативному файлу."""
    if sys.platform.startswith("android"):
        arch = os.uname().machine
        sub = {
            "aarch64": "android/arm64-v8a",
            "armv7l": "android/armeabi-v7a",
            "armv8": "android/arm64-v8a",
        }.get(arch, "android/arm64-v8a")
        fname = "libtgwsproxy.so"
    elif sys.platform.startswith("linux"):
        sub = "linux-x86_64"
        fname = "libtgwsproxy.so"
    elif sys.platform == "win32":
        arch = os.uname().machine if hasattr(os, "uname") else ""
        sub = "windows-x64" if arch.endswith("64") or sys.maxsize > 2**32 else "windows-x86"
        fname = "tgwsproxy.dll"
    else:
        raise OSError(f"Unsupported platform for native library: {sys.platform}")

    for base in _candidate_dirs():
        lib_path = base / sub / fname
        if lib_path.exists():
            return lib_path
    raise FileNotFoundError(f"Нативная библиотека не найдена: {sub}/{fname}")


_LIB_PATH = _resolve_lib_path()
_lib = ctypes.CDLL(str(_LIB_PATH))


# ---------------------------------------------------------------------------
# Сигнатуры экспортов
# ---------------------------------------------------------------------------

_int = ctypes.c_int
_char_p = ctypes.c_char_p
_void_p = ctypes.c_void_p

_lib.StartProxy.argtypes = [_char_p, _int, _char_p, _char_p, _int]
_lib.StartProxy.restype = _int

_lib.StopProxy.argtypes = []
_lib.StopProxy.restype = _int

_lib.NotifyNetworkChanged.argtypes = []
_lib.NotifyNetworkChanged.restype = None

_lib.SetLogVerbose.argtypes = [_int]
_lib.SetLogVerbose.restype = None

_lib.SetPoolSize.argtypes = [_int]
_lib.SetPoolSize.restype = None

_lib.SetBufferSizeKb.argtypes = [_int]
_lib.SetBufferSizeKb.restype = None

_lib.SetSecret.argtypes = [_char_p]
_lib.SetSecret.restype = None

_lib.SetCfProxyConfig.argtypes = [_int, _int, _char_p]
_lib.SetCfProxyConfig.restype = None

_lib.SetCfWorkerDomains.argtypes = [_char_p]
_lib.SetCfWorkerDomains.restype = None

_lib.SetCfProxyCacheDir.argtypes = [_char_p]
_lib.SetCfProxyCacheDir.restype = None

_lib.SetFakeTlsDomain.argtypes = [_char_p]
_lib.SetFakeTlsDomain.restype = None

_lib.SetDisableSecure.argtypes = [_int]
_lib.SetDisableSecure.restype = None

_lib.SetForceTestDc.argtypes = [_int]
_lib.SetForceTestDc.restype = None

_lib.SetProxyProtocol.argtypes = [_int]
_lib.SetProxyProtocol.restype = None

_lib.SetH2Enabled.argtypes = [_int]
_lib.SetH2Enabled.restype = None

_lib.GetSecretWithPrefix.argtypes = []
_lib.GetSecretWithPrefix.restype = _void_p

_lib.GetStats.argtypes = []
_lib.GetStats.restype = _void_p

_lib.FreeString.argtypes = [_void_p]
_lib.FreeString.restype = None


# ---------------------------------------------------------------------------
# Обёртки над экспортами
# ---------------------------------------------------------------------------


def StartProxy(host: str, port: int, dc_ips: str, secret: str, verbose: int) -> int:
    return _lib.StartProxy(
        host.encode("utf-8"),
        _int(port),
        dc_ips.encode("utf-8"),
        secret.encode("utf-8"),
        _int(verbose),
    )


def StopProxy() -> int:
    return _lib.StopProxy()


def NotifyNetworkChanged() -> None:
    _lib.NotifyNetworkChanged()


def SetLogVerbose(verbose: int) -> None:
    _lib.SetLogVerbose(_int(verbose))


def SetPoolSize(size: int) -> None:
    _lib.SetPoolSize(_int(size))


def SetBufferSizeKb(kb: int) -> None:
    _lib.SetBufferSizeKb(_int(kb))


def SetSecret(secret: str) -> None:
    _lib.SetSecret(secret.encode("utf-8"))


def SetCfProxyConfig(enabled: int, priority: int, user_domain: str) -> None:
    _lib.SetCfProxyConfig(
        _int(enabled), _int(priority), user_domain.encode("utf-8")
    )


def SetCfWorkerDomains(domains: str) -> None:
    _lib.SetCfWorkerDomains(domains.encode("utf-8"))


def SetCfProxyCacheDir(cache_dir: str) -> None:
    _lib.SetCfProxyCacheDir(cache_dir.encode("utf-8"))


def SetFakeTlsDomain(domain: str) -> None:
    _lib.SetFakeTlsDomain(domain.encode("utf-8"))


def SetDisableSecure(v: int) -> None:
    _lib.SetDisableSecure(_int(v))


def SetForceTestDc(v: int) -> None:
    _lib.SetForceTestDc(_int(v))


def SetProxyProtocol(v: int) -> None:
    _lib.SetProxyProtocol(_int(v))


def SetH2Enabled(v: int) -> None:
    _lib.SetH2Enabled(_int(v))


def _take_string(ptr) -> str | None:
    if not ptr:
        return None
    try:
        return ctypes.string_at(ptr).decode("utf-8")
    finally:
        _lib.FreeString(ptr)


def GetSecretWithPrefix() -> str | None:
    return _take_string(_lib.GetSecretWithPrefix())


def GetStats() -> str | None:
    return _take_string(_lib.GetStats())


def FreeString(ptr) -> None:
    _lib.FreeString(ptr)
