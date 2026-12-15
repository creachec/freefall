@echo off
title Freefall Voz (Windows — Estilo Skydive)
cd /d "%~dp0"
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\run-windows.ps1" -Command voice -Mode drive -AllowDrive -Tts system
if errorlevel 1 (
    echo.
    echo Freefall encerrou com erro (%errorlevel%). Pressione qualquer tecla para fechar.
    pause >nul
)
