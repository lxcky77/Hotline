@echo off
rem Makes victory-report.txt from your newest Hotline run (hardware, fps, memory, warnings) and puts it on your Desktop.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0Report-Log.ps1" %*
pause
