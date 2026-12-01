@echo off
rem Hotline 0.1.0: Series S raster (ray-traced lighting off; lowest VRAM footprint). Extra arguments pass through (e.g. 30, fg, fastcopy, safe).
call "%~dp0Play-hotline.cmd" s raster %*
