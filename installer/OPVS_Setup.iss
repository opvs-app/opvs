#ifndef AppVersion
  #define AppVersion "1.0.0"
#endif
#ifndef AppVersionNumeric
  #define AppVersionNumeric "1.0.0.0"
#endif
#ifndef StageDir
  #define StageDir "..\dist\stage"
#endif
#ifndef OutDir
  #define OutDir "..\dist"
#endif
#ifndef AppIcon
  #define AppIcon "..\assets\opvs.ico"
#endif

[Setup]
AppId={{8F3B9C1E-7A42-4D9E-9B51-2C6A1D8E4F03}}
AppName=OPVS
AppVersion={#AppVersion}
AppVerName=OPVS v{#AppVersion}
AppPublisher=OPVS
AppPublisherURL=https://github.com/opvs-app/opvs
AppSupportURL=https://github.com/opvs-app/opvs/issues
AppUpdatesURL=https://github.com/opvs-app/opvs/releases
VersionInfoVersion={#AppVersionNumeric}
DefaultDirName={localappdata}\Programs\OPVS
DefaultGroupName=OPVS
DisableProgramGroupPage=yes
UninstallDisplayName=OPVS
UninstallDisplayIcon={app}\opvs.exe
SetupIconFile={#AppIcon}
OutputDir={#OutDir}
OutputBaseFilename=OPVS_Setup_v{#AppVersion}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
CloseApplications=yes
RestartApplications=no
ChangesAssociations=yes

[Languages]
Name: "russian"; MessagesFile: "compiler:Languages\Russian.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[CustomMessages]
russian.TaskAutostart=Запускать OPVS свёрнутым в трей при старте Windows
english.TaskAutostart=Start OPVS minimized to tray with Windows
russian.TaskFileAssoc=Зарегистрировать файловые ассоциации и Icon Pack (MKV, MP4, FLAC, MP3, CUE и др.)
english.TaskFileAssoc=Register media file associations & Icon Pack (MKV, MP4, FLAC, MP3, CUE, etc.)

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"
Name: "fileassoc"; Description: "{cm:TaskFileAssoc}"; GroupDescription: "{cm:AdditionalIcons}"
Name: "autostart"; Description: "{cm:TaskAutostart}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#StageDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{group}\OPVS"; Filename: "{app}\opvs.exe"; IconFilename: "{app}\assets\opvs.ico"
Name: "{group}\{cm:UninstallProgram,OPVS}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\OPVS"; Filename: "{app}\opvs.exe"; IconFilename: "{app}\assets\opvs.ico"; Tasks: desktopicon

[Registry]
; Автозапуск (HKCU\...\Run)
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "OPVS"; ValueData: """{app}\opvs.exe"" --minimized"; Tasks: autostart; Flags: uninsdeletevalue

; Регистрация приложения для Windows 10/11 (без прав администратора)
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe"; ValueType: string; ValueName: "FriendlyAppName"; ValueData: "OPVS"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\assets\opvs.ico"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\opvs.exe"" ""%1"""; Tasks: fileassoc

Root: HKCU; Subkey: "Software\OPVS\Capabilities"; ValueType: string; ValueName: "ApplicationName"; ValueData: "OPVS"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\OPVS\Capabilities"; ValueType: string; ValueName: "ApplicationDescription"; ValueData: "OPVS — Studio Media Player & Watch Party"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\OPVS\Capabilities"; ValueType: string; ValueName: "ApplicationIcon"; ValueData: "{app}\assets\opvs.ico"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\RegisteredApplications"; ValueType: string; ValueName: "OPVS"; ValueData: "Software\OPVS\Capabilities"; Tasks: fileassoc; Flags: uninsdeletevalue

; --- Видео (7 форматов, ресурсы #101..=#106 в assets\opvs_icons.dll) ---
; .mkv
Root: HKCU; Subkey: "Software\Classes\OPVS.MKV"; ValueType: string; ValueName: ""; ValueData: "OPVS MKV Video"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\OPVS.MKV\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\assets\opvs_icons.dll,-101"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.MKV\shell\open"; ValueType: string; ValueName: ""; ValueData: "Open with OPVS"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.MKV\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\opvs.exe"" ""%1"""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\.mkv\OpenWithProgids"; ValueType: string; ValueName: "OPVS.MKV"; ValueData: ""; Tasks: fileassoc; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\SupportedTypes"; ValueType: string; ValueName: ".mkv"; ValueData: ""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\OPVS\Capabilities\FileAssociations"; ValueType: string; ValueName: ".mkv"; ValueData: "OPVS.MKV"; Tasks: fileassoc

; .mp4
Root: HKCU; Subkey: "Software\Classes\OPVS.MP4"; ValueType: string; ValueName: ""; ValueData: "OPVS MP4 Video"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\OPVS.MP4\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\assets\opvs_icons.dll,-102"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.MP4\shell\open"; ValueType: string; ValueName: ""; ValueData: "Open with OPVS"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.MP4\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\opvs.exe"" ""%1"""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\.mp4\OpenWithProgids"; ValueType: string; ValueName: "OPVS.MP4"; ValueData: ""; Tasks: fileassoc; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\SupportedTypes"; ValueType: string; ValueName: ".mp4"; ValueData: ""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\OPVS\Capabilities\FileAssociations"; ValueType: string; ValueName: ".mp4"; ValueData: "OPVS.MP4"; Tasks: fileassoc

; .avi
Root: HKCU; Subkey: "Software\Classes\OPVS.AVI"; ValueType: string; ValueName: ""; ValueData: "OPVS AVI Video"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\OPVS.AVI\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\assets\opvs_icons.dll,-103"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.AVI\shell\open"; ValueType: string; ValueName: ""; ValueData: "Open with OPVS"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.AVI\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\opvs.exe"" ""%1"""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\.avi\OpenWithProgids"; ValueType: string; ValueName: "OPVS.AVI"; ValueData: ""; Tasks: fileassoc; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\SupportedTypes"; ValueType: string; ValueName: ".avi"; ValueData: ""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\OPVS\Capabilities\FileAssociations"; ValueType: string; ValueName: ".avi"; ValueData: "OPVS.AVI"; Tasks: fileassoc

; .webm
Root: HKCU; Subkey: "Software\Classes\OPVS.WEBM"; ValueType: string; ValueName: ""; ValueData: "OPVS WebM Video"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\OPVS.WEBM\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\assets\opvs_icons.dll,-104"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.WEBM\shell\open"; ValueType: string; ValueName: ""; ValueData: "Open with OPVS"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.WEBM\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\opvs.exe"" ""%1"""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\.webm\OpenWithProgids"; ValueType: string; ValueName: "OPVS.WEBM"; ValueData: ""; Tasks: fileassoc; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\SupportedTypes"; ValueType: string; ValueName: ".webm"; ValueData: ""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\OPVS\Capabilities\FileAssociations"; ValueType: string; ValueName: ".webm"; ValueData: "OPVS.WEBM"; Tasks: fileassoc

; .mov
Root: HKCU; Subkey: "Software\Classes\OPVS.MOV"; ValueType: string; ValueName: ""; ValueData: "OPVS MOV Video"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\OPVS.MOV\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\assets\opvs_icons.dll,-105"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.MOV\shell\open"; ValueType: string; ValueName: ""; ValueData: "Open with OPVS"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.MOV\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\opvs.exe"" ""%1"""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\.mov\OpenWithProgids"; ValueType: string; ValueName: "OPVS.MOV"; ValueData: ""; Tasks: fileassoc; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\SupportedTypes"; ValueType: string; ValueName: ".mov"; ValueData: ""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\OPVS\Capabilities\FileAssociations"; ValueType: string; ValueName: ".mov"; ValueData: "OPVS.MOV"; Tasks: fileassoc

; .ts
Root: HKCU; Subkey: "Software\Classes\OPVS.TS"; ValueType: string; ValueName: ""; ValueData: "OPVS TS Video"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\OPVS.TS\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\assets\opvs_icons.dll,-106"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.TS\shell\open"; ValueType: string; ValueName: ""; ValueData: "Open with OPVS"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.TS\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\opvs.exe"" ""%1"""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\.ts\OpenWithProgids"; ValueType: string; ValueName: "OPVS.TS"; ValueData: ""; Tasks: fileassoc; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\SupportedTypes"; ValueType: string; ValueName: ".ts"; ValueData: ""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\OPVS\Capabilities\FileAssociations"; ValueType: string; ValueName: ".ts"; ValueData: "OPVS.TS"; Tasks: fileassoc

; .m4v (ресурс mp4 = -102)
Root: HKCU; Subkey: "Software\Classes\OPVS.M4V"; ValueType: string; ValueName: ""; ValueData: "OPVS M4V Video"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\OPVS.M4V\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\assets\opvs_icons.dll,-102"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.M4V\shell\open"; ValueType: string; ValueName: ""; ValueData: "Open with OPVS"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.M4V\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\opvs.exe"" ""%1"""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\.m4v\OpenWithProgids"; ValueType: string; ValueName: "OPVS.M4V"; ValueData: ""; Tasks: fileassoc; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\SupportedTypes"; ValueType: string; ValueName: ".m4v"; ValueData: ""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\OPVS\Capabilities\FileAssociations"; ValueType: string; ValueName: ".m4v"; ValueData: "OPVS.M4V"; Tasks: fileassoc

; --- Аудио (17 форматов, ресурсы #111..=#125 в assets\opvs_icons.dll) ---
; .flac
Root: HKCU; Subkey: "Software\Classes\OPVS.FLAC"; ValueType: string; ValueName: ""; ValueData: "OPVS FLAC Audio"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\OPVS.FLAC\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\assets\opvs_icons.dll,-111"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.FLAC\shell\open"; ValueType: string; ValueName: ""; ValueData: "Open with OPVS"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.FLAC\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\opvs.exe"" ""%1"""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\.flac\OpenWithProgids"; ValueType: string; ValueName: "OPVS.FLAC"; ValueData: ""; Tasks: fileassoc; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\SupportedTypes"; ValueType: string; ValueName: ".flac"; ValueData: ""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\OPVS\Capabilities\FileAssociations"; ValueType: string; ValueName: ".flac"; ValueData: "OPVS.FLAC"; Tasks: fileassoc

; .mp3
Root: HKCU; Subkey: "Software\Classes\OPVS.MP3"; ValueType: string; ValueName: ""; ValueData: "OPVS MP3 Audio"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\OPVS.MP3\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\assets\opvs_icons.dll,-112"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.MP3\shell\open"; ValueType: string; ValueName: ""; ValueData: "Open with OPVS"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.MP3\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\opvs.exe"" ""%1"""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\.mp3\OpenWithProgids"; ValueType: string; ValueName: "OPVS.MP3"; ValueData: ""; Tasks: fileassoc; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\SupportedTypes"; ValueType: string; ValueName: ".mp3"; ValueData: ""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\OPVS\Capabilities\FileAssociations"; ValueType: string; ValueName: ".mp3"; ValueData: "OPVS.MP3"; Tasks: fileassoc

; .wav
Root: HKCU; Subkey: "Software\Classes\OPVS.WAV"; ValueType: string; ValueName: ""; ValueData: "OPVS WAV Audio"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\OPVS.WAV\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\assets\opvs_icons.dll,-113"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.WAV\shell\open"; ValueType: string; ValueName: ""; ValueData: "Open with OPVS"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.WAV\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\opvs.exe"" ""%1"""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\.wav\OpenWithProgids"; ValueType: string; ValueName: "OPVS.WAV"; ValueData: ""; Tasks: fileassoc; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\SupportedTypes"; ValueType: string; ValueName: ".wav"; ValueData: ""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\OPVS\Capabilities\FileAssociations"; ValueType: string; ValueName: ".wav"; ValueData: "OPVS.WAV"; Tasks: fileassoc

; .ogg
Root: HKCU; Subkey: "Software\Classes\OPVS.OGG"; ValueType: string; ValueName: ""; ValueData: "OPVS OGG Audio"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\OPVS.OGG\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\assets\opvs_icons.dll,-114"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.OGG\shell\open"; ValueType: string; ValueName: ""; ValueData: "Open with OPVS"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.OGG\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\opvs.exe"" ""%1"""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\.ogg\OpenWithProgids"; ValueType: string; ValueName: "OPVS.OGG"; ValueData: ""; Tasks: fileassoc; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\SupportedTypes"; ValueType: string; ValueName: ".ogg"; ValueData: ""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\OPVS\Capabilities\FileAssociations"; ValueType: string; ValueName: ".ogg"; ValueData: "OPVS.OGG"; Tasks: fileassoc

; .opus
Root: HKCU; Subkey: "Software\Classes\OPVS.OPUS"; ValueType: string; ValueName: ""; ValueData: "OPVS Opus Audio"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\OPVS.OPUS\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\assets\opvs_icons.dll,-115"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.OPUS\shell\open"; ValueType: string; ValueName: ""; ValueData: "Open with OPVS"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.OPUS\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\opvs.exe"" ""%1"""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\.opus\OpenWithProgids"; ValueType: string; ValueName: "OPVS.OPUS"; ValueData: ""; Tasks: fileassoc; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\SupportedTypes"; ValueType: string; ValueName: ".opus"; ValueData: ""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\OPVS\Capabilities\FileAssociations"; ValueType: string; ValueName: ".opus"; ValueData: "OPVS.OPUS"; Tasks: fileassoc

; .m4a
Root: HKCU; Subkey: "Software\Classes\OPVS.M4A"; ValueType: string; ValueName: ""; ValueData: "OPVS M4A Audio"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\OPVS.M4A\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\assets\opvs_icons.dll,-116"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.M4A\shell\open"; ValueType: string; ValueName: ""; ValueData: "Open with OPVS"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.M4A\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\opvs.exe"" ""%1"""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\.m4a\OpenWithProgids"; ValueType: string; ValueName: "OPVS.M4A"; ValueData: ""; Tasks: fileassoc; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\SupportedTypes"; ValueType: string; ValueName: ".m4a"; ValueData: ""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\OPVS\Capabilities\FileAssociations"; ValueType: string; ValueName: ".m4a"; ValueData: "OPVS.M4A"; Tasks: fileassoc

; .aac
Root: HKCU; Subkey: "Software\Classes\OPVS.AAC"; ValueType: string; ValueName: ""; ValueData: "OPVS AAC Audio"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\OPVS.AAC\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\assets\opvs_icons.dll,-117"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.AAC\shell\open"; ValueType: string; ValueName: ""; ValueData: "Open with OPVS"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.AAC\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\opvs.exe"" ""%1"""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\.aac\OpenWithProgids"; ValueType: string; ValueName: "OPVS.AAC"; ValueData: ""; Tasks: fileassoc; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\SupportedTypes"; ValueType: string; ValueName: ".aac"; ValueData: ""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\OPVS\Capabilities\FileAssociations"; ValueType: string; ValueName: ".aac"; ValueData: "OPVS.AAC"; Tasks: fileassoc

; .alac
Root: HKCU; Subkey: "Software\Classes\OPVS.ALAC"; ValueType: string; ValueName: ""; ValueData: "OPVS ALAC Audio"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\OPVS.ALAC\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\assets\opvs_icons.dll,-118"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.ALAC\shell\open"; ValueType: string; ValueName: ""; ValueData: "Open with OPVS"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.ALAC\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\opvs.exe"" ""%1"""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\.alac\OpenWithProgids"; ValueType: string; ValueName: "OPVS.ALAC"; ValueData: ""; Tasks: fileassoc; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\SupportedTypes"; ValueType: string; ValueName: ".alac"; ValueData: ""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\OPVS\Capabilities\FileAssociations"; ValueType: string; ValueName: ".alac"; ValueData: "OPVS.ALAC"; Tasks: fileassoc

; .aiff
Root: HKCU; Subkey: "Software\Classes\OPVS.AIFF"; ValueType: string; ValueName: ""; ValueData: "OPVS AIFF Audio"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\OPVS.AIFF\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\assets\opvs_icons.dll,-119"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.AIFF\shell\open"; ValueType: string; ValueName: ""; ValueData: "Open with OPVS"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.AIFF\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\opvs.exe"" ""%1"""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\.aiff\OpenWithProgids"; ValueType: string; ValueName: "OPVS.AIFF"; ValueData: ""; Tasks: fileassoc; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\SupportedTypes"; ValueType: string; ValueName: ".aiff"; ValueData: ""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\OPVS\Capabilities\FileAssociations"; ValueType: string; ValueName: ".aiff"; ValueData: "OPVS.AIFF"; Tasks: fileassoc

; .aif (ресурс aiff = -119)
Root: HKCU; Subkey: "Software\Classes\OPVS.AIF"; ValueType: string; ValueName: ""; ValueData: "OPVS AIFF Audio"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\OPVS.AIF\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\assets\opvs_icons.dll,-119"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.AIF\shell\open"; ValueType: string; ValueName: ""; ValueData: "Open with OPVS"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.AIF\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\opvs.exe"" ""%1"""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\.aif\OpenWithProgids"; ValueType: string; ValueName: "OPVS.AIF"; ValueData: ""; Tasks: fileassoc; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\SupportedTypes"; ValueType: string; ValueName: ".aif"; ValueData: ""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\OPVS\Capabilities\FileAssociations"; ValueType: string; ValueName: ".aif"; ValueData: "OPVS.AIF"; Tasks: fileassoc

; .ape
Root: HKCU; Subkey: "Software\Classes\OPVS.APE"; ValueType: string; ValueName: ""; ValueData: "OPVS Monkey's Audio"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\OPVS.APE\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\assets\opvs_icons.dll,-120"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.APE\shell\open"; ValueType: string; ValueName: ""; ValueData: "Open with OPVS"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.APE\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\opvs.exe"" ""%1"""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\.ape\OpenWithProgids"; ValueType: string; ValueName: "OPVS.APE"; ValueData: ""; Tasks: fileassoc; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\SupportedTypes"; ValueType: string; ValueName: ".ape"; ValueData: ""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\OPVS\Capabilities\FileAssociations"; ValueType: string; ValueName: ".ape"; ValueData: "OPVS.APE"; Tasks: fileassoc

; .wv
Root: HKCU; Subkey: "Software\Classes\OPVS.WV"; ValueType: string; ValueName: ""; ValueData: "OPVS WavPack Audio"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\OPVS.WV\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\assets\opvs_icons.dll,-121"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.WV\shell\open"; ValueType: string; ValueName: ""; ValueData: "Open with OPVS"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.WV\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\opvs.exe"" ""%1"""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\.wv\OpenWithProgids"; ValueType: string; ValueName: "OPVS.WV"; ValueData: ""; Tasks: fileassoc; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\SupportedTypes"; ValueType: string; ValueName: ".wv"; ValueData: ""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\OPVS\Capabilities\FileAssociations"; ValueType: string; ValueName: ".wv"; ValueData: "OPVS.WV"; Tasks: fileassoc

; .mpc
Root: HKCU; Subkey: "Software\Classes\OPVS.MPC"; ValueType: string; ValueName: ""; ValueData: "OPVS Musepack Audio"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\OPVS.MPC\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\assets\opvs_icons.dll,-122"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.MPC\shell\open"; ValueType: string; ValueName: ""; ValueData: "Open with OPVS"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.MPC\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\opvs.exe"" ""%1"""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\.mpc\OpenWithProgids"; ValueType: string; ValueName: "OPVS.MPC"; ValueData: ""; Tasks: fileassoc; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\SupportedTypes"; ValueType: string; ValueName: ".mpc"; ValueData: ""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\OPVS\Capabilities\FileAssociations"; ValueType: string; ValueName: ".mpc"; ValueData: "OPVS.MPC"; Tasks: fileassoc

; .wma
Root: HKCU; Subkey: "Software\Classes\OPVS.WMA"; ValueType: string; ValueName: ""; ValueData: "OPVS WMA Audio"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\OPVS.WMA\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\assets\opvs_icons.dll,-123"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.WMA\shell\open"; ValueType: string; ValueName: ""; ValueData: "Open with OPVS"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.WMA\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\opvs.exe"" ""%1"""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\.wma\OpenWithProgids"; ValueType: string; ValueName: "OPVS.WMA"; ValueData: ""; Tasks: fileassoc; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\SupportedTypes"; ValueType: string; ValueName: ".wma"; ValueData: ""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\OPVS\Capabilities\FileAssociations"; ValueType: string; ValueName: ".wma"; ValueData: "OPVS.WMA"; Tasks: fileassoc

; .dsf
Root: HKCU; Subkey: "Software\Classes\OPVS.DSF"; ValueType: string; ValueName: ""; ValueData: "OPVS DSD Audio"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\OPVS.DSF\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\assets\opvs_icons.dll,-124"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.DSF\shell\open"; ValueType: string; ValueName: ""; ValueData: "Open with OPVS"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.DSF\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\opvs.exe"" ""%1"""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\.dsf\OpenWithProgids"; ValueType: string; ValueName: "OPVS.DSF"; ValueData: ""; Tasks: fileassoc; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\SupportedTypes"; ValueType: string; ValueName: ".dsf"; ValueData: ""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\OPVS\Capabilities\FileAssociations"; ValueType: string; ValueName: ".dsf"; ValueData: "OPVS.DSF"; Tasks: fileassoc

; .dff (ресурс dsf = -124)
Root: HKCU; Subkey: "Software\Classes\OPVS.DFF"; ValueType: string; ValueName: ""; ValueData: "OPVS DSD Audio"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\OPVS.DFF\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\assets\opvs_icons.dll,-124"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.DFF\shell\open"; ValueType: string; ValueName: ""; ValueData: "Open with OPVS"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.DFF\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\opvs.exe"" ""%1"""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\.dff\OpenWithProgids"; ValueType: string; ValueName: "OPVS.DFF"; ValueData: ""; Tasks: fileassoc; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\SupportedTypes"; ValueType: string; ValueName: ".dff"; ValueData: ""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\OPVS\Capabilities\FileAssociations"; ValueType: string; ValueName: ".dff"; ValueData: "OPVS.DFF"; Tasks: fileassoc

; .cue
Root: HKCU; Subkey: "Software\Classes\OPVS.CUE"; ValueType: string; ValueName: ""; ValueData: "OPVS CUE Sheet"; Tasks: fileassoc; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\OPVS.CUE\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\assets\opvs_icons.dll,-125"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.CUE\shell\open"; ValueType: string; ValueName: ""; ValueData: "Open with OPVS"; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\OPVS.CUE\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\opvs.exe"" ""%1"""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\Classes\.cue\OpenWithProgids"; ValueType: string; ValueName: "OPVS.CUE"; ValueData: ""; Tasks: fileassoc; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Applications\opvs.exe\SupportedTypes"; ValueType: string; ValueName: ".cue"; ValueData: ""; Tasks: fileassoc
Root: HKCU; Subkey: "Software\OPVS\Capabilities\FileAssociations"; ValueType: string; ValueName: ".cue"; ValueData: "OPVS.CUE"; Tasks: fileassoc

[Run]
Filename: "{app}\opvs.exe"; Description: "{cm:LaunchProgram,OPVS}"; Flags: nowait postinstall skipifsilent
Filename: "{app}\opvs.exe"; Parameters: "--post-update-cleanup"; Flags: nowait; Check: HasLaunchOpvsParam

[Code]
function HasLaunchOpvsParam: Boolean;
var
  I: Integer;
begin
  Result := False;
  for I := 1 to ParamCount do
  begin
    if CompareText(ParamStr(I), '/LAUNCHOPVS') = 0 then
    begin
      Result := True;
      Exit;
    end;
  end;
end;
