#!/usr/bin/env python3
"""Windows-only runtime check: NSIS passive-upgrade relaunch + MSI MajorUpgrade.

Runs on Windows CI right after `scripts/package-native-windows.py` builds the
real installers. Builds throwaway stub installers (tiny rustc binaries, no
network) and verifies:

* Test 1: an in-place NSIS passive upgrade (`-setup.exe /P /UPDATE /R /ARGS
  ...`) shuts down the running app via RestartManager, replaces the exe, and
  relaunches it with the passed args; `uninstall.exe /S` then removes cleanly.
* Test 2: a mock Tauri 1.0.31 per-machine MSI (same UpgradeCode, 1.0.31) is
  replaced by MajorUpgrade (not left side-by-side) when the new MSI installs
  with `AUTOLAUNCHAPP=True`, and the new binary is launched with LAUNCHAPPARGS.

Both paths also exercise the original 1.x Desktop shortcut after the updater
has exited. Run only in a disposable Windows profile.
"""

import argparse
import importlib.util
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from unittest.mock import patch

REPO_ROOT = Path(__file__).resolve().parents[1]
PROD_UPGRADE_CODE = "01DB3BDD-CD8F-5CAA-A3D1-A6C6760CF502"
MOCK_PRODUCT_CODE = "{7A5B8C9D-1E2F-4A6B-8C3D-000000001031}"
MOCK_COMPONENT_GUID = "7A5B8C9D-1E2F-4A6B-8C3D-000000002031"
STUB_VERSION = "2.0.99"

OLD_RS = """\
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--uninstall-cleanup") {
        return;
    }
    // Wait until RestartManager shuts us down during the upgrade.
    loop {
        std::thread::sleep(std::time::Duration::from_secs(3600));
    }
}
"""

NEW_RS = """\
fn main() {
    let mut probe_file: Option<String> = None;
    let mut rest: Vec<String> = Vec::new();
    for arg in std::env::args().skip(1) {
        if let Some(path) = arg.strip_prefix("--probe-file=") {
            probe_file = Some(path.trim_matches('"').to_string());
        } else {
            rest.push(arg);
        }
    }
    if rest.iter().any(|a| a == "--uninstall-cleanup") {
        return;
    }
    let marker = probe_file
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("BLOCKFIELD_UPGRADE_PROBE").map(std::path::PathBuf::from))
        .unwrap_or_else(|| std::env::temp_dir().join("blockfield-upgrade-probe.txt"));
    let _ = std::fs::write(&marker, format!("relaunched argv={rest:?}\\n"));
}
"""

MOCK_WXS = """\
<?xml version="1.0" encoding="UTF-8"?>
<Wix xmlns="http://schemas.microsoft.com/wix/2006/wi">
  <Product Id="__PRODUCT__" Name="Blockfield Launcher" Language="1033" Version="1.0.31" Manufacturer="Blockfield" UpgradeCode="__UPGRADE__">
    <Package InstallerVersion="500" Compressed="yes" InstallScope="perMachine" Description="Blockfield Launcher (mock 1.0.31)" />
    <MajorUpgrade AllowSameVersionUpgrades="yes" DowngradeErrorMessage="A newer version is installed." Schedule="afterInstallInitialize" />
    <MediaTemplate EmbedCab="yes" />
    <Directory Id="TARGETDIR" Name="SourceDir">
      <Directory Id="ProgramFiles64Folder">
        <Directory Id="INSTALLFOLDER" Name="blockfield-launcher" />
      </Directory>
    </Directory>
    <DirectoryRef Id="INSTALLFOLDER">
      <Component Id="MockExe" Guid="__COMPONENT__">
        <File Id="MockExecutable" Name="blockfield-launcher.exe" Source="__OLD_EXE__" />
        <RegistryValue Root="HKLM" Key="Software\\Blockfield\\blockfield-launcher" Name="InstallDir" Type="string" Value="[INSTALLFOLDER]" KeyPath="yes" />
      </Component>
    </DirectoryRef>
    <Feature Id="Main" Title="Main" Level="1">
      <ComponentRef Id="MockExe" />
    </Feature>
  </Product>
</Wix>
"""


def _load_win_pkg():
    spec = importlib.util.spec_from_file_location(
        "package_native_windows", REPO_ROOT / "scripts" / "package-native-windows.py"
    )
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def _run(cmd, **kwargs):
    return subprocess.run(cmd, **kwargs)


def _msi_log_tail(log: Path, lines: int = 60) -> str:
    try:
        text = log.read_text(encoding="utf-8", errors="replace").splitlines()
    except OSError:
        return "<missing log>"
    return "\n".join(text[-lines:])


def _reg_key_exists(root, path: str) -> bool:
    import winreg

    try:
        with winreg.OpenKey(root, path):
            return True
    except OSError:
        return False


def _delete_reg_key(root, path: str) -> None:
    import winreg

    try:
        winreg.DeleteKey(root, path)
    except OSError:
        pass


def _wait_gone(proc: "subprocess.Popen", timeout: float = 10.0) -> bool:
    deadline = time.time() + timeout
    while time.time() < deadline:
        if proc.poll() is not None:
            return True
        time.sleep(0.2)
    return proc.poll() is not None


def _compile_stub(work: Path, name: str, source: str) -> Path:
    rustc = shutil.which("rustc")
    if not rustc:
        raise RuntimeError("rustc not found on PATH")
    src = work / f"{name}.rs"
    exe = work / f"{name}.exe"
    src.write_text(source, encoding="utf-8")
    _run([rustc, "-O", "--edition", "2021", str(src), "-o", str(exe)], check=True)
    return exe


def _wait_file(path: Path, timeout: float = 15.0) -> bool:
    deadline = time.time() + timeout
    while time.time() < deadline:
        if path.is_file() and path.stat().st_size > 0:
            return True
        time.sleep(0.2)
    return path.is_file()


def _install_tauri_nsis(work: Path, win_pkg) -> tuple[Path, Path]:
    # The released 1.0.31 NSIS pair carries matching PE versions and writes
    # a quoted uninstall location. Use a custom path containing spaces.
    launcher_dir = work / "Tauri 1.x"
    launcher_dir.mkdir(exist_ok=True)
    (launcher_dir / "keep.txt").write_text("user data")
    source = work / "tauri.nsi"
    source.write_text(
        r"""
Unicode true
RequestExecutionLevel user
SilentInstall silent
OutFile "tauri.exe"
VIProductVersion "1.0.31.0"
VIAddVersionKey "FileVersion" "1.0.31"
VIAddVersionKey "FileDescription" "blockfield-launcher"
VIAddVersionKey "LegalCopyright" "Blockfield"
Section
  ; Exercise a short parent in the registration even when TEMP uses long
  ; names. The shell normally returns the expanded path for this shortcut.
  GetFullPathName /SHORT $0 "$EXEDIR"
  StrCmp $0 "" 0 +2
    StrCpy $0 "$EXEDIR"
  StrCpy $INSTDIR "$0\Tauri 1.x"
  SetOutPath "$INSTDIR"
  CopyFiles /SILENT "$EXEPATH" "$INSTDIR\blockfield-launcher.exe"
  WriteUninstaller "$INSTDIR\uninstall.exe"
  WriteRegStr HKCU "Software\blockfield\blockfield-launcher" "" "$INSTDIR"
  StrCpy $0 "Software\Microsoft\Windows\CurrentVersion\Uninstall\blockfield-launcher"
  WriteRegStr HKCU "$0" "DisplayName" "blockfield-launcher"
  WriteRegStr HKCU "$0" "DisplayVersion" "1.0.31"
  WriteRegStr HKCU "$0" "MainBinaryName" "blockfield-launcher.exe"
  WriteRegStr HKCU "$0" "InstallLocation" '"$INSTDIR"'
  WriteRegStr HKCU "$0" "UninstallString" '"$INSTDIR\uninstall.exe"'
  CreateShortcut "$DESKTOP\blockfield-launcher.lnk" "$INSTDIR\blockfield-launcher.exe"
  FileOpen $0 "$EXEDIR\desktop.txt" w
  FileWriteUTF16LE $0 "$DESKTOP\blockfield-launcher.lnk"
  FileClose $0
SectionEnd
Section Uninstall
  Delete "$INSTDIR\keep.txt"
SectionEnd
""",
        encoding="utf-8",
    )
    _run([str(win_pkg.find_makensis()), "/V2", str(source)], cwd=work, check=True)
    _run([str(work / "tauri.exe")], check=True, timeout=60)
    link = Path((work / "desktop.txt").read_text(encoding="utf-16-le"))
    assert link.is_file()
    assert (launcher_dir / "blockfield-launcher.exe").is_file()
    return launcher_dir, link


def _check_second_launch(
    launcher_dir: Path, link: Path, installed: Path, probe: Path
) -> None:
    assert (launcher_dir / "keep.txt").read_text() == "user data"
    assert link.is_file(), "upgrade dropped the original Desktop shortcut"
    # Read the saved link in the 64-bit shell before activation. A broken
    # target can otherwise surface as just ERROR_CANCELLED on a CI runner.
    result = _run(
        [
            "powershell.exe",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$link = (New-Object -ComObject WScript.Shell).CreateShortcut($env:BF_LINK); "
            "[Console]::OutputEncoding = [Text.Encoding]::UTF8; "
            "$link.TargetPath; $link.WorkingDirectory",
        ],
        env={**os.environ, "BF_LINK": str(link)},
        capture_output=True,
        encoding="utf-8-sig",
        check=True,
        timeout=30,
    )
    fields = result.stdout.splitlines()
    assert len(fields) == 2 and Path(fields[0]).resolve() == installed.resolve(), (
        f"expected shortcut to {installed}, got target and working directory {fields!r}"
    )
    assert Path(fields[1]).resolve() == installed.parent.resolve(), (
        f"wrong working directory: {fields!r}"
    )
    with patch.dict(os.environ, BLOCKFIELD_UPGRADE_PROBE=str(probe)):
        os.startfile(link, arguments=f'--probe-file="{probe}"')
        assert _wait_file(probe), "original shortcut did not launch the new executable"


def test_nsis_upgrade(
    work: Path, win_pkg, setup_exe: Path, old_exe: Path, new_exe: Path
) -> None:
    import winreg

    local_app = Path(os.environ["LOCALAPPDATA"])
    install_dir = local_app / "blockfield-launcher"
    backup_dir = work / "nsis-backup"
    probe = work / "nsis-probe.txt"
    running = None
    had_install = install_dir.exists()
    try:
        if had_install:
            shutil.move(str(install_dir), str(backup_dir))
        install_dir.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(old_exe, install_dir / "blockfield-launcher.exe")

        running = subprocess.Popen([str(install_dir / "blockfield-launcher.exe")])
        time.sleep(0.5)
        assert running.poll() is None, "stub old.exe exited before the upgrade"

        env = os.environ.copy()
        env["BLOCKFIELD_UPGRADE_PROBE"] = str(probe)
        upgrade = _run(
            f'"{setup_exe}" /P /UPDATE /R /ARGS --probe-ok --probe-file="{probe}"',
            env=env,
            timeout=180,
        )
        assert upgrade.returncode == 0, f"setup exit={upgrade.returncode}"
        assert _wait_gone(running), "old.exe still running after passive upgrade"
        installed = install_dir / "blockfield-launcher.exe"
        assert installed.is_file(), "blockfield-launcher.exe missing after upgrade"
        assert installed.read_bytes() == new_exe.read_bytes(), (
            "exe was not replaced with the new binary"
        )
        assert _wait_file(probe), "relaunched binary never wrote its probe file"
        marker = probe.read_text(encoding="utf-8", errors="replace")
        assert "--probe-ok" in marker, f"relaunch lost /ARGS: {marker!r}"

        # Copy uninstall.exe out and pass `_?=<install_dir>` so NSIS runs
        # synchronously without spawning a detached temp copy.
        tmp_uninst = work / "uninstall-sync.exe"
        shutil.copyfile(install_dir / "uninstall.exe", tmp_uninst)
        uninstall = _run(
            f'"{tmp_uninst}" /S _?={install_dir}',
            timeout=180,
        )
        assert uninstall.returncode == 0, f"uninstall exit={uninstall.returncode}"
        assert not installed.exists(), "exe left behind by uninstall.exe /S"
        print("NSIS passive upgrade + relaunch + uninstall: OK")

        legacy, link = _install_tauri_nsis(work, win_pkg)
        # A later setup has changed the product key but the original Tauri
        # shortcut and uninstall registration still point to the custom dir.
        winreg.SetValue(
            winreg.HKEY_CURRENT_USER,
            r"Software\Blockfield\blockfield-launcher",
            winreg.REG_SZ,
            str(install_dir),
        )
        _run([str(setup_exe), "/P", "/UPDATE"], check=True, timeout=180)
        assert (legacy / installed.name).read_bytes() == new_exe.read_bytes()
        assert not installed.exists(), "NSIS created a second installation"
        _check_second_launch(
            legacy, link, legacy / installed.name, work / "nsis-second.txt"
        )
        shutil.copyfile(legacy / "uninstall.exe", tmp_uninst)
        _run(f'"{tmp_uninst}" /S _?={legacy}', check=True, timeout=180)
        print("NSIS Tauri custom directory + second launch: OK")
    finally:
        if running is not None and running.poll() is None:
            running.kill()

        for key in (
            r"Software\Blockfield\blockfield-launcher",
            r"Software\Microsoft\Windows\CurrentVersion\Uninstall\blockfield-launcher",
        ):
            _delete_reg_key(winreg.HKEY_CURRENT_USER, key)
        shutil.rmtree(install_dir, ignore_errors=True)
        if had_install and backup_dir.exists():
            shutil.move(str(backup_dir), str(install_dir))


def test_msi_upgrade(
    work: Path, win_pkg, new_exe: Path, msi_out: Path, failures: list
) -> None:
    import winreg

    candle, light = win_pkg.find_wix()
    mock_dir = work / "mock131"
    mock_dir.mkdir(parents=True, exist_ok=True)
    old_exe = _compile_stub(mock_dir, "old", OLD_RS)
    (mock_dir / "mock.wxs").write_text(
        MOCK_WXS.replace("__PRODUCT__", MOCK_PRODUCT_CODE)
        .replace("__UPGRADE__", PROD_UPGRADE_CODE)
        .replace("__COMPONENT__", MOCK_COMPONENT_GUID)
        .replace("__OLD_EXE__", str(old_exe)),
        encoding="utf-8",
    )
    _run(
        [str(candle), "-nologo", "-arch", "x64", "-out", "mock.wixobj", "mock.wxs"],
        cwd=mock_dir,
        check=True,
    )
    mock_msi = mock_dir / "mock-1.0.31.msi"
    _run(
        [str(light), "-nologo", "-spdb", "-out", str(mock_msi), "mock.wixobj"],
        cwd=mock_dir,
        check=True,
    )
    mock_log = work / "mock-install.log"
    installed_exe = Path(
        r"C:\Program Files\blockfield-launcher\blockfield-launcher.exe"
    )
    mock_uninstall_key = (
        r"Software\Microsoft\Windows\CurrentVersion\Uninstall"
        + "\\"
        + MOCK_PRODUCT_CODE
    )
    probe = work / "msi-probe.txt"
    try:
        install = _run(
            ["msiexec", "/i", str(mock_msi), "/qn", "/L*v", str(mock_log)],
            timeout=240,
        )
        assert install.returncode == 0, (
            f"mock 1.0.31 install exit={install.returncode}\n{_msi_log_tail(mock_log)}"
        )
        assert installed_exe.is_file(), "mock 1.0.31 exe missing in Program Files"
        assert installed_exe.read_bytes() == old_exe.read_bytes()

        legacy, link = _install_tauri_nsis(work, win_pkg)
        upgrade_log = work / "msi-upgrade.log"
        # Mirror tauri-plugin-updater: `/passive /promptrestart` (never `/qn`
        # with `/promptrestart`) and doubled quotes inside `LAUNCHAPPARGS` so
        # spaces in `probe` survive both msiexec and ExeCommand parsing.
        upgrade = _run(
            f'msiexec /i "{msi_out}" /passive /promptrestart AUTOLAUNCHAPP=True '
            f'LAUNCHAPPARGS="--msi-probe-ok --probe-file=""{probe}""" '
            f'/L*v "{upgrade_log}"',
            timeout=240,
        )
        assert upgrade.returncode == 0, (
            f"upgrade exit={upgrade.returncode}\n{_msi_log_tail(upgrade_log)}"
        )
        assert not _reg_key_exists(winreg.HKEY_LOCAL_MACHINE, mock_uninstall_key), (
            "mock 1.0.31 MSI still installed: MajorUpgrade left it side-by-side\n"
            + _msi_log_tail(upgrade_log)
        )
        assert installed_exe.is_file(), "upgraded exe missing in Program Files"
        assert installed_exe.read_bytes() == new_exe.read_bytes(), (
            "MSI did not replace the exe with the new binary"
        )
        assert _wait_file(probe), "AUTOLAUNCHAPP never launched the new binary"
        marker = probe.read_text(encoding="utf-8", errors="replace")
        assert "--msi-probe-ok" in marker, f"launch lost LAUNCHAPPARGS: {marker!r}"

        _check_second_launch(legacy, link, installed_exe, work / "msi-second.txt")
        assert not (legacy / installed_exe.name).exists(), "MSI left Tauri behind"
        assert not (legacy / "uninstall.exe").exists()
        assert not _reg_key_exists(
            winreg.HKEY_CURRENT_USER,
            r"Software\Microsoft\Windows\CurrentVersion\Uninstall\blockfield-launcher",
        )
        link.unlink()
        print("MSI migration of per-user Tauri shortcut + second launch: OK")

        uninstall_log = work / "msi-uninstall.log"
        uninstall = _run(
            ["msiexec", "/x", str(msi_out), "/qn", "/L*v", str(uninstall_log)],
            timeout=240,
        )
        assert uninstall.returncode == 0, (
            f"uninstall exit={uninstall.returncode}\n{_msi_log_tail(uninstall_log)}"
        )
        assert not installed_exe.exists(), "exe left behind by msiexec /x"
        print("MSI MajorUpgrade + AUTOLAUNCHAPP relaunch + uninstall: OK")
    finally:
        for log in (mock_log, work / "msi-upgrade.log", work / "msi-uninstall.log"):
            if failures and log.is_file():
                print(f"--- {log.name} (tail) ---")
                print(_msi_log_tail(log, 80))
        _run(
            ["msiexec", "/x", str(msi_out), "/qn"],
            timeout=120,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        _run(
            ["msiexec", "/x", MOCK_PRODUCT_CODE, "/qn"],
            timeout=120,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        for proc_name in ("blockfield-launcher.exe",):
            _run(
                ["taskkill", "/F", "/IM", proc_name],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", help="Directory holding the smoke-built installers")
    parser.add_argument("--version", help="Version of the smoke-built installers")
    parser.parse_args(argv)

    if os.name != "nt":
        print("test-windows-upgrade: skip (Windows-only)")
        return 0

    win_pkg = _load_win_pkg()
    win_pkg.find_wix()
    if not (shutil.which("makensis") or shutil.which("makensis.exe")):
        try:
            win_pkg.find_makensis()
        except FileNotFoundError as error:
            print(f"test-windows-upgrade: missing NSIS: {error}")
            return 1

    failures: list = []
    with tempfile.TemporaryDirectory(prefix="win-upgrade-") as tmp:
        work = Path(tmp)
        new_exe = _compile_stub(work, "new", NEW_RS)
        old_exe = _compile_stub(work, "old", OLD_RS)
        stub_out = work / "stub-installers"
        msi_out, setup_exe = win_pkg.build_windows_installers(
            new_exe, STUB_VERSION, stub_out
        )
        try:
            test_nsis_upgrade(work, win_pkg, setup_exe, old_exe, new_exe)
        except Exception as error:  # noqa: BLE001 - report, then still run MSI test
            failures.append(f"NSIS: {error}")
            print(f"NSIS test FAILED: {error}")
        try:
            test_msi_upgrade(work, win_pkg, new_exe, msi_out, failures)
        except Exception as error:  # noqa: BLE001 - finally blocks already cleaned up
            failures.append(f"MSI: {error}")
            print(f"MSI test FAILED: {error}")

    if failures:
        print("test-windows-upgrade FAILED:")
        for failure in failures:
            print(f"  - {failure}")
        return 1
    print("test-windows-upgrade: all runtime upgrade checks passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
