@echo off
rem Retire le blocage Windows (fichier telecharge d'Internet) de dictia.exe,
rem a placer dans le meme dossier que dictia.exe.
if not exist "%~dp0dictia.exe" (
  echo dictia.exe est introuvable : placez ce fichier dans le meme dossier.
  pause
  exit /b 1
)
powershell -NoProfile -ExecutionPolicy Bypass -Command "Unblock-File -LiteralPath '%~dp0dictia.exe'"
echo Dictia est debloque. Vous pouvez lancer dictia.exe.
pause
