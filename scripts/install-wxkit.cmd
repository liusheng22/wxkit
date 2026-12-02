@echo off
setlocal
rem wxkit installer (Windows, native cmd; requires Windows 10 1803+ for curl.exe/tar.exe)
rem
rem Usage (cmd):
rem   curl -fsSL https://raw.githubusercontent.com/liusheng22/wxkit/main/scripts/install-wxkit.cmd -o "%TEMP%\install-wxkit.cmd" && "%TEMP%\install-wxkit.cmd"
rem
rem Options (environment variables):
rem   WXKIT_REPO            default: liusheng22/wxkit
rem   WXKIT_DOWNLOAD_BASE   default: https://github.com (mirror override)
rem   INSTALL_DIR           default: %LOCALAPPDATA%\Programs\wxkit
rem   WXKIT_VERSION         default: latest
rem   WXKIT_NO_PATH_MODIFY  set to skip adding INSTALL_DIR to the user PATH
rem
rem NOTE: keep this file ASCII-only and CRLF.

if not defined WXKIT_REPO set "WXKIT_REPO=liusheng22/wxkit"
if not defined WXKIT_DOWNLOAD_BASE set "WXKIT_DOWNLOAD_BASE=https://github.com"
if not defined INSTALL_DIR set "INSTALL_DIR=%LOCALAPPDATA%\Programs\wxkit"
if not defined WXKIT_VERSION set "WXKIT_VERSION=latest"

rem Pin curl/tar to System32 so user PATH (e.g. Git Bash GNU tar) cannot
rem shadow them: GNU tar rejects "C:\..." paths and zip archives.
set "CURL=%SystemRoot%\System32\curl.exe"
set "TAR=%SystemRoot%\System32\tar.exe"
if not exist "%CURL%" (echo error: curl.exe not found in System32 ^(requires Windows 10 1803+^)& exit /b 1)
if not exist "%TAR%" (echo error: tar.exe not found in System32 ^(requires Windows 10 1803+^)& exit /b 1)

if "%WXKIT_VERSION%"=="latest" (
  set "URL=%WXKIT_DOWNLOAD_BASE%/%WXKIT_REPO%/releases/latest/download/wxkit-x86_64-windows.zip"
) else (
  set "URL=%WXKIT_DOWNLOAD_BASE%/%WXKIT_REPO%/releases/download/%WXKIT_VERSION%/wxkit-x86_64-windows.zip"
)

set "TMPDIR=%TEMP%\wxkit-%RANDOM%"
mkdir "%TMPDIR%" || exit /b 1

echo download: %URL%
"%CURL%" -fsSL --retry 3 -o "%TMPDIR%\wxkit.zip" "%URL%" || (echo error: download failed& exit /b 1)

"%TAR%" -xf "%TMPDIR%\wxkit.zip" -C "%TMPDIR%" || (echo error: extract failed& exit /b 1)

if not exist "%TMPDIR%\wxkit.exe" (echo error: wxkit.exe not found in package& exit /b 1)

if not exist "%INSTALL_DIR%" mkdir "%INSTALL_DIR%" || exit /b 1

rem Windows does not allow overwriting a running exe, but renaming it is fine.
if exist "%INSTALL_DIR%\wxkit.exe" (
  move /y "%INSTALL_DIR%\wxkit.exe" "%INSTALL_DIR%\wxkit.exe.old" >nul || (echo error: cannot move old wxkit.exe& exit /b 1)
)
copy /y "%TMPDIR%\wxkit.exe" "%INSTALL_DIR%\wxkit.exe" >nul || (echo error: copy failed& exit /b 1)
if exist "%INSTALL_DIR%\wxkit.exe.old" del /q "%INSTALL_DIR%\wxkit.exe.old" >nul 2>nul

echo installed: %INSTALL_DIR%\wxkit.exe
echo verify: wxkit --help

if defined WXKIT_NO_PATH_MODIFY (
  echo skipped PATH modification ^(WXKIT_NO_PATH_MODIFY is set^)
  goto :cleanup
)

set "USER_PATH="
for /f "skip=2 tokens=2,*" %%a in ('reg query "HKCU\Environment" /v Path 2^>nul') do set "USER_PATH=%%b"

if defined USER_PATH (
  echo ;%USER_PATH%; | find /i ";%INSTALL_DIR%;" >nul && (
    echo PATH already contains %INSTALL_DIR%
    goto :cleanup
  )
)

if not defined USER_PATH (
  set "NEW_PATH=%INSTALL_DIR%"
) else (
  set "NEW_PATH=%USER_PATH%;%INSTALL_DIR%"
)

reg add "HKCU\Environment" /v Path /t REG_EXPAND_SZ /d "%NEW_PATH%" /f >nul || (
  echo warn: failed to update user PATH, add %INSTALL_DIR% manually
  goto :cleanup
)
echo added %INSTALL_DIR% to user PATH ^(takes effect in new terminals^)

:cleanup
if exist "%TMPDIR%" rmdir /s /q "%TMPDIR%"
endlocal
