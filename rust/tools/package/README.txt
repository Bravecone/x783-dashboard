X783 Dashboard {VERSION}
========================
For the UGREEN Nexode Pro 300W (X783) charger, on Windows 10 or 11 (64-bit).

UNOFFICIAL. An independent project, not made, endorsed or supported by UGREEN.
"UGREEN" and "Nexode" are trademarks of their owner and only name the hardware
this program works with. It uses interfaces that UGREEN does not document, so an
update by UGREEN can stop functions from working. It comes without warranty.


START
1. Compare the checksum of the ZIP with the one on its download page. In
   PowerShell:
      Get-FileHash .\<name of the ZIP>
   If they differ, delete the ZIP.
2. Unpack the whole ZIP into a folder of your own, for example
   %LOCALAPPDATA%\Programs\X783 Dashboard. Do not start it inside the ZIP.
3. Start x783-app.exe. The program is not signed, so Windows can warn about an
   unknown publisher. If the checksum was right: More info, Run anyway.
4. Choose how to connect: a charger that is already in your UGREEN account, a
   new one, or Bluetooth without an account.

Nothing is installed, and no administrator rights are needed. The program needs
no other software.


UPDATE
Exit the program with the menu of its tray icon, then replace the files in the
folder. Settings are kept, because they are not in that folder.


MOVE
If "Start with Windows" is on, switch it off before you move the folder and on
again afterwards.


REMOVE
1. Switch off "Start with Windows" on the System page and exit the program.
2. Delete its folder.
3. Delete the data:
      %APPDATA%\UGREEN X783 Dashboard        settings, encrypted sign-ins
      %LOCALAPPDATA%\UGREEN X783 Dashboard   logs, pictures
      Documents\UGREEN X783 Telemetry        recordings, if you made any
The charger stays registered in your UGREEN account.


LICENCE
Copyright (c) 2026 Bravecone. Released under the MIT License, see LICENSE.txt.
The components have their own licences, among them Slint under its royalty-free
licence. Their texts are in LICENSES.txt.
