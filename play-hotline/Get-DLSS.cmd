@echo off
rem Run once: downloads the NVIDIA Streamline/DLSS files (about 70 MB) from NVIDIA-RTX/Streamline on GitHub
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0Get-DLSS.ps1" %*
echo.
pause
