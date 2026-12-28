@echo off
setlocal DisableDelayedExpansion
"%~dp0redis-tui-rust.exe" --connection-form
set "rc=%errorlevel%"
if "%rc%"=="0" exit /b 0
echo Redis TUI failed with exit code %rc%. 1>&2
echo Extract the complete ZIP and run inside an interactive Windows console. 1>&2
ver 1>&2
echo Closing in 15 seconds. Press a key to close now. 1>&2
"%SystemRoot%\System32\timeout.exe" /t 15 >nul 2>nul
exit /b %rc%
