; VoltGet — NSIS hooks for the Tauri installer.
;
; The app registers its Native Messaging host per user, at runtime, under
; HKCU (see voltget-browser::registration). Uninstalling therefore has to take
; those registrations away: a key left behind points at an executable that no
; longer exists, and the browser goes on offering VoltGet as a target for
; every download.
;
; Only VoltGet's own key is removed, never the NativeMessagingHosts parent —
; that belongs to the browser and holds other applications' hosts.
;
; The host id is `com.voltget.native` (voltget-browser::HOST_NAME).
;
; Brave reads Chrome's key on Windows, which is why removing Chrome's removes
; Brave's too. Its own key is cleared as well in case a future Brave build
; starts reading it.
;
; VoltGet installs per machine, into Program Files, with UAC (installMode
; perMachine). The installer runs elevated and Tauri's SetContext makes
; SHCTX mean HKLM: what belongs to the installation (the toast identity,
; the installer language, the install folder) is written there, for every
; user. What each user's VoltGet registers at run time (browser hosts,
; autostart, protocol handlers) stays under that user's HKCU and is removed
; for the user who uninstalls.

; ── The setup file's own properties ─────────────────────────────────────
; Tauri's template writes ProductName, FileDescription, LegalCopyright,
; FileVersion and ProductVersion, and a second definition of any of them is
; a compile error; these three complete what Windows shows for the setup.
; This file is included before the template's !defines, so the version comes
; from the app crate's Cargo.toml (kept equal to the workspace version by
; scripts/version.js and a shell test), and the name is the one Tauri gives
; the setup. /LANG=1033 is explicit: without it a key goes to whichever
; language was named last. installer_tests.rs holds these to tauri.conf.json.
!searchparse /file "${__FILEDIR__}\..\Cargo.toml" 'version = "' VOLTGET_SETUP_VERSION '"'
VIAddVersionKey /LANG=1033 "CompanyName" "KazeKode"
VIAddVersionKey /LANG=1033 "InternalName" "VoltGet-setup"
VIAddVersionKey /LANG=1033 "OriginalFilename" "VoltGet_${VOLTGET_SETUP_VERSION}_x64-setup.exe"

; ── Repair and Modify in Settings › Apps ────────────────────────────────
; Tauri's template registers NoModify=1 and NoRepair=1 on the uninstall
; entry, and VoltGet keeps them on purpose. Tauri's uninstaller has no repair
; mode and the setup file is not kept after installing, so a Repair button
; could not perform a reliable repair. What does repair VoltGet: running
; VoltGet Setup again (its "Add/Reinstall components" option rewrites the
; application files and keeps settings and downloads), and Browser
; Integration › Repair All, which rewrites every browser's registration.

; ── WebView2 ────────────────────────────────────────────────────────────
; The installer embeds Microsoft's Evergreen WebView2 bootstrapper
; (tauri.conf.json webviewInstallMode embedBootstrapper). With the Runtime
; installed, nothing is downloaded or run. Without it, the bootstrapper
; downloads and installs the Evergreen Runtime; offline, or with downloads
; from Microsoft blocked, it fails and Tauri's WebView2 section aborts with a
; line in the details list. .onInstFailed (Tauri defines none) then says what
; happened and what to do. Only a failure with the Runtime still missing
; gets this message: every other step runs after WebView2 is in place, and
; the one before it (EarlyChecks) aborts only a silent downgrade. A silent
; install shows nothing and exits with NSIS's failure code.
;
; English is named last so the template's VIAddVersionKey lines, which name
; no language, still describe the English version block.
LangString voltgetWebView2Failed 1025 "يحتاج VoltGet إلى Microsoft Edge WebView2 Runtime، ولم يتمكن برنامج الإعداد من تثبيته.$\r$\n$\r$\nيحصل برنامج الإعداد على WebView2 Runtime من Microsoft عبر الإنترنت. تأكد من أن هذا الكمبيوتر متصل بالإنترنت وأن التنزيلات من Microsoft غير محظورة، ثم شغّل إعداد VoltGet مرة أخرى.$\r$\n$\r$\nعلى جهاز لا يمكنه الاتصال بالإنترنت، ثبّت WebView2 Runtime أولًا (المثبّت المستقل Evergreen من Microsoft)، ثم شغّل إعداد VoltGet مرة أخرى."
LangString voltgetWebView2Failed 1036 "VoltGet a besoin de Microsoft Edge WebView2 Runtime, et le programme d'installation n'a pas pu l'installer.$\r$\n$\r$\nLe programme d'installation télécharge le Runtime depuis Microsoft. Vérifiez que ce PC est connecté à Internet et que les téléchargements depuis Microsoft ne sont pas bloqués, puis relancez l'installation de VoltGet.$\r$\n$\r$\nSur un PC sans accès à Internet, installez d'abord WebView2 Runtime (le programme d'installation autonome Evergreen de Microsoft), puis relancez l'installation de VoltGet."
LangString voltgetWebView2Failed 1031 "VoltGet benötigt die Microsoft Edge WebView2 Runtime, und das Setup konnte sie nicht installieren.$\r$\n$\r$\nDas Setup lädt die Runtime über das Internet von Microsoft. Prüfen Sie, ob dieser PC online ist und Downloads von Microsoft nicht blockiert werden, und starten Sie das VoltGet-Setup dann erneut.$\r$\n$\r$\nAuf einem PC ohne Internetzugang installieren Sie zuerst die WebView2 Runtime (den eigenständigen Evergreen-Installer von Microsoft) und starten dann das VoltGet-Setup erneut."
LangString voltgetWebView2Failed 1034 "VoltGet necesita Microsoft Edge WebView2 Runtime y el programa de instalación no pudo instalarlo.$\r$\n$\r$\nEl programa de instalación descarga el Runtime de Microsoft por Internet. Comprueba que este PC tiene conexión y que las descargas de Microsoft no están bloqueadas, y vuelve a ejecutar la instalación de VoltGet.$\r$\n$\r$\nEn un PC sin conexión a Internet, instala primero WebView2 Runtime (el instalador independiente Evergreen de Microsoft) y vuelve a ejecutar la instalación de VoltGet."
LangString voltgetWebView2Failed 1046 "O VoltGet precisa do Microsoft Edge WebView2 Runtime, e a instalação não conseguiu instalá-lo.$\r$\n$\r$\nA instalação baixa o Runtime da Microsoft pela internet. Verifique se este PC está conectado e se os downloads da Microsoft não estão bloqueados e execute a instalação do VoltGet novamente.$\r$\n$\r$\nEm um PC sem acesso à internet, instale primeiro o WebView2 Runtime (o instalador autônomo Evergreen da Microsoft) e execute a instalação do VoltGet novamente."
LangString voltgetWebView2Failed 1040 "VoltGet richiede Microsoft Edge WebView2 Runtime e l'installazione non è riuscita a installarlo.$\r$\n$\r$\nL'installazione scarica il Runtime da Microsoft tramite Internet. Verifica che questo PC sia connesso e che i download da Microsoft non siano bloccati, quindi esegui di nuovo l'installazione di VoltGet.$\r$\n$\r$\nSu un PC senza accesso a Internet, installa prima WebView2 Runtime (il programma di installazione autonomo Evergreen di Microsoft), quindi esegui di nuovo l'installazione di VoltGet."
LangString voltgetWebView2Failed 1055 "VoltGet, Microsoft Edge WebView2 Runtime gerektirir ve kurulum bunu yükleyemedi.$\r$\n$\r$\nKurulum, Runtime'ı internet üzerinden Microsoft'tan indirir. Bu bilgisayarın çevrimiçi olduğunu ve Microsoft'tan indirmelerin engellenmediğini denetleyin, ardından VoltGet Kurulumu'nu yeniden çalıştırın.$\r$\n$\r$\nİnternete bağlanamayan bir bilgisayarda önce WebView2 Runtime'ı (Microsoft'un Evergreen Tek Başına Yükleyicisi) yükleyin, ardından VoltGet Kurulumu'nu yeniden çalıştırın."
LangString voltgetWebView2Failed 1049 "Для VoltGet нужна среда Microsoft Edge WebView2 Runtime, и программе установки не удалось её установить.$\r$\n$\r$\nПрограмма установки загружает Runtime с сайта Microsoft через интернет. Проверьте, что компьютер подключён к интернету и загрузки с Microsoft не заблокированы, и снова запустите установку VoltGet.$\r$\n$\r$\nНа компьютере без доступа к интернету сначала установите WebView2 Runtime (автономный установщик Evergreen от Microsoft), затем снова запустите установку VoltGet."
LangString voltgetWebView2Failed 1058 "Для VoltGet потрібне середовище Microsoft Edge WebView2 Runtime, і програмі встановлення не вдалося його встановити.$\r$\n$\r$\nПрограма встановлення завантажує Runtime з сайту Microsoft через інтернет. Перевірте, що комп'ютер підключено до інтернету і завантаження з Microsoft не заблоковано, і знову запустіть встановлення VoltGet.$\r$\n$\r$\nНа комп'ютері без доступу до інтернету спершу встановіть WebView2 Runtime (автономний інсталятор Evergreen від Microsoft), а потім знову запустіть встановлення VoltGet."
LangString voltgetWebView2Failed 1043 "VoltGet heeft Microsoft Edge WebView2 Runtime nodig, en de installatie kon die niet installeren.$\r$\n$\r$\nDe installatie haalt de Runtime via internet op bij Microsoft. Controleer of deze pc online is en of downloads van Microsoft niet worden geblokkeerd, en start de installatie van VoltGet opnieuw.$\r$\n$\r$\nInstalleer op een pc zonder internettoegang eerst WebView2 Runtime (het zelfstandige Evergreen-installatieprogramma van Microsoft) en start daarna de installatie van VoltGet opnieuw."
LangString voltgetWebView2Failed 1066 "VoltGet cần Microsoft Edge WebView2 Runtime và trình cài đặt không cài được thành phần này.$\r$\n$\r$\nTrình cài đặt tải Runtime từ Microsoft qua Internet. Hãy kiểm tra máy tính này đã kết nối mạng và việc tải xuống từ Microsoft không bị chặn, rồi chạy lại trình cài đặt VoltGet.$\r$\n$\r$\nTrên máy tính không thể kết nối Internet, hãy cài WebView2 Runtime trước (trình cài đặt độc lập Evergreen của Microsoft), rồi chạy lại trình cài đặt VoltGet."
LangString voltgetWebView2Failed 1041 "VoltGet には Microsoft Edge WebView2 Runtime が必要ですが、セットアップでインストールできませんでした。$\r$\n$\r$\nセットアップは Runtime をインターネット経由で Microsoft から取得します。この PC がインターネットに接続されていて、Microsoft からのダウンロードがブロックされていないことを確認してから、VoltGet のセットアップをもう一度実行してください。$\r$\n$\r$\nインターネットに接続できない PC では、先に WebView2 Runtime (Microsoft の Evergreen スタンドアロン インストーラー) をインストールしてから、VoltGet のセットアップをもう一度実行してください。"
LangString voltgetWebView2Failed 1042 "VoltGet에는 Microsoft Edge WebView2 Runtime이 필요하지만 설치 프로그램이 이를 설치하지 못했습니다.$\r$\n$\r$\n설치 프로그램은 인터넷을 통해 Microsoft에서 Runtime을 받습니다. 이 PC가 인터넷에 연결되어 있고 Microsoft에서의 다운로드가 차단되지 않았는지 확인한 다음 VoltGet 설치를 다시 실행하세요.$\r$\n$\r$\n인터넷에 연결할 수 없는 PC에서는 먼저 WebView2 Runtime(Microsoft의 Evergreen 독립 실행형 설치 관리자)을 설치한 다음 VoltGet 설치를 다시 실행하세요."
LangString voltgetWebView2Failed 2052 "VoltGet 需要 Microsoft Edge WebView2 Runtime，但安装程序未能安装它。$\r$\n$\r$\n安装程序会通过互联网从 Microsoft 获取该 Runtime。请确认这台电脑已联网，且未阻止从 Microsoft 下载，然后重新运行 VoltGet 安装程序。$\r$\n$\r$\n如果这台电脑无法联网，请先安装 WebView2 Runtime（Microsoft 的 Evergreen 独立安装程序），然后重新运行 VoltGet 安装程序。"
LangString voltgetWebView2Failed 1028 "VoltGet 需要 Microsoft Edge WebView2 Runtime，但安裝程式無法安裝它。$\r$\n$\r$\n安裝程式會透過網際網路從 Microsoft 取得該 Runtime。請確認這台電腦已連線，且未封鎖從 Microsoft 下載，然後重新執行 VoltGet 安裝程式。$\r$\n$\r$\n如果這台電腦無法連線，請先安裝 WebView2 Runtime（Microsoft 的 Evergreen 獨立安裝程式），然後重新執行 VoltGet 安裝程式。"
LangString voltgetWebView2Failed 1033 "VoltGet needs the Microsoft Edge WebView2 Runtime, and setup could not install it.$\r$\n$\r$\nSetup gets the Runtime from Microsoft over the internet. Check that this PC is online and that downloads from Microsoft are not blocked, then run VoltGet Setup again.$\r$\n$\r$\nOn a PC that cannot go online, install the WebView2 Runtime first (Microsoft's Evergreen Standalone Installer), then run VoltGet Setup again."

; The same registry values Tauri's WebView2 section reads; "0.0.0.0" is how
; Microsoft marks a Runtime that is registered but not installed.
!define VOLTGET_WEBVIEW2_CLIENT "Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}"
Function .onInstFailed
  ${If} ${RunningX64}
    ReadRegStr $0 HKLM "SOFTWARE\WOW6432Node\${VOLTGET_WEBVIEW2_CLIENT}" "pv"
  ${Else}
    ReadRegStr $0 HKLM "SOFTWARE\${VOLTGET_WEBVIEW2_CLIENT}" "pv"
  ${EndIf}
  ${If} $0 == ""
  ${OrIf} $0 == "0.0.0.0"
    ReadRegStr $0 HKCU "SOFTWARE\${VOLTGET_WEBVIEW2_CLIENT}" "pv"
  ${EndIf}
  ${If} $0 == ""
  ${OrIf} $0 == "0.0.0.0"
    MessageBox MB_ICONSTOP|MB_OK "$(voltgetWebView2Failed)" /SD IDOK
  ${EndIf}
FunctionEnd

; A per-user install from an earlier build (%LOCALAPPDATA%\VoltGet, its
; uninstall entry under HKCU) is replaced, not left beside the new one: its
; uninstaller runs in update mode, which removes its files and its entry but
; keeps its registrations, autostart and the app data (the new copy repairs
; the registrations' paths at its first start, as after any move). Its
; shortcuts, which would point at the removed copy, are removed here.
!macro NSIS_HOOK_PREINSTALL
  ReadRegStr $R8 HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\VoltGet" "UninstallString"
  ReadRegStr $R9 HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\VoltGet" "InstallLocation"
  ${If} $R8 != ""
  ${AndIf} $R9 != ""
    ; Both are written quoted.
    StrCpy $R7 $R9 1
    ${If} $R7 == '"'
      StrCpy $R9 $R9 -1 1
    ${EndIf}
    ExecWait '"$R9\uninstall.exe" /S /UPDATE _?=$R9'
    Delete "$R9\uninstall.exe"
    RMDir "$R9"
    DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\VoltGet"
    DeleteRegKey HKCU "Software\VoltGet\VoltGet"
    SetShellVarContext current
    Delete "$SMPROGRAMS\VoltGet.lnk"
    Delete "$DESKTOP\VoltGet.lnk"
    SetShellVarContext all
  ${EndIf}
!macroend

; The language picked in the installer's selector, as a Windows LCID. VoltGet
; reads it once, on its first launch, and only if the user has never chosen a
; language in the app (so an upgrade never resets one). The app decides how
; much it counts: English offered only because the installer has no Polish,
; Hindi… does not override a Windows language VoltGet supports, and a generic
; Arabic installer on Egyptian Windows still starts in Egyptian Arabic.
; See firstRunLocale in the renderer's i18n/locales.ts.
!macro NSIS_HOOK_POSTINSTALL
  WriteRegStr SHCTX "Software\VoltGet" "InstallerLanguage" "$LANGUAGE"

  ; Who VoltGet is, to Windows' notifications (src/toast.rs): its
  ; AppUserModelID, the name and the icon a toast shows. Without it the app
  ; draws its own notice window instead. Rewritten on every install and
  ; update, so the icon path follows the install folder. Per machine: every
  ; user's VoltGet is this one.
  WriteRegStr SHCTX "Software\Classes\AppUserModelId\com.voltget.desktop" "DisplayName" "VoltGet"
  WriteRegStr SHCTX "Software\Classes\AppUserModelId\com.voltget.desktop" "IconUri" "$INSTDIR\notification-icon.png"
!macroend

; "Delete the application data" (the uninstaller's checkbox, off by default,
; never in a silent uninstall): Tauri's uninstaller then removes the data
; folders, which hold the resume state and the payloads of downloads staged
; on the data folder's volume. A download staged on another volume keeps its
; payload in <volume>\.VoltGet\staging\<owner>, listed in the data folder;
; VoltGet's command line removes exactly those folders, before the data
; folder and the command line itself are gone. Nothing but folders shaped
; like VoltGet's own staging folders is removed (voltget_core::storage).
; The list is in the Core's state folder: Tauri's app data folder (Roaming,
; app_data_dir) + "state", as src/lib.rs builds it. An earlier hook pointed
; at the Local folder, where nothing is written, and so removed nothing.
!macro NSIS_HOOK_PREUNINSTALL
  ${If} $DeleteAppDataCheckboxState = 1
  ${AndIf} $UpdateMode <> 1
    SetShellVarContext current
    nsExec::Exec '"$INSTDIR\voltget-cli.exe" remove-staging --data "$APPDATA\com.voltget.desktop\state"'
    Pop $0
    SetShellVarContext all
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ; No DetailPrint here: the uninstaller runs in the installer's language, and
  ; a custom English line would be the only untranslated text in it.

  ; An update (the in-app updater starts the installer with /UPDATE) is not
  ; an uninstall. Tauri's installer does not run the uninstaller in update
  ; mode at all; if one ever does, VoltGet's registrations stay: the new
  ; copy lives in the same folder, and the app repairs them at its next
  ; launch if the path changed. Only a real uninstall removes them.
  ${If} $UpdateMode = 1
    Goto voltget_hooks_done
  ${EndIf}

  DeleteRegKey HKCU "Software\Google\Chrome\NativeMessagingHosts\com.voltget.native"
  DeleteRegKey HKCU "Software\Microsoft\Edge\NativeMessagingHosts\com.voltget.native"
  DeleteRegKey HKCU "Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\com.voltget.native"
  DeleteRegKey HKCU "Software\Mozilla\NativeMessagingHosts\com.voltget.native"

  ; The manifests those keys pointed at name the host executable too, so they
  ; are removed with them. Only VoltGet's own files: each folder goes only if
  ; it is then empty, and the job store, settings and download history live
  ; elsewhere in the app data and are left alone.
  Delete "$LOCALAPPDATA\com.voltget.desktop\native-messaging\com.voltget.native.chrome.json"
  Delete "$LOCALAPPDATA\com.voltget.desktop\native-messaging\com.voltget.native.edge.json"
  Delete "$LOCALAPPDATA\com.voltget.desktop\native-messaging\com.voltget.native.brave.json"
  Delete "$LOCALAPPDATA\com.voltget.desktop\native-messaging\com.voltget.native.firefox.json"
  ; A build that shared one manifest between the Chromium browsers.
  Delete "$LOCALAPPDATA\com.voltget.desktop\native-messaging\com.voltget.native.chromium.json"
  RMDir  "$LOCALAPPDATA\com.voltget.desktop\native-messaging"

  ; Start with Windows (src/autostart.rs): the per-user Run value, and the
  ; switch Windows keeps beside it for Task Manager's Startup apps. Only
  ; VoltGet's own values: both keys hold every other application's entry.
  ; Download history, settings and the job store are user data and are left
  ; alone.
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "VoltGet"
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run" "VoltGet"

  ; Windows integration (src/protocol.rs): VoltGet's own ProgIDs, its own
  ; capabilities, its entry in RegisteredApplications and its Open-with entry
  ; for .torrent. Never the shared magnet or .torrent keys, and never the
  ; user's default choice: if that still names VoltGet, Windows finds the
  ; ProgID gone and asks the user again.
  DeleteRegKey HKCU "Software\Classes\VoltGet.Magnet"
  DeleteRegKey HKCU "Software\Classes\VoltGet.Torrent"
  DeleteRegValue HKCU "Software\Classes\.torrent\OpenWithProgids" "VoltGet.Torrent"
  DeleteRegKey HKCU "Software\VoltGet\Capabilities"
  DeleteRegValue HKCU "Software\RegisteredApplications" "VoltGet"

  ; VoltGet's notification identity (src/toast.rs). Only its own id: the
  ; AppUserModelId key holds every other application's. Per machine now,
  ; and per user where an earlier build put it.
  DeleteRegKey SHCTX "Software\Classes\AppUserModelId\com.voltget.desktop"
  DeleteRegKey HKCU "Software\Classes\AppUserModelId\com.voltget.desktop"

  ; The folder the last install went to, which Tauri's uninstaller forgets
  ; only when app data is deleted too. Left behind, it is a VoltGet key that
  ; outlives VoltGet, and the next install silently goes back to a folder
  ; the user may have removed. Found by installing an actual copy.
  DeleteRegKey SHCTX "Software\VoltGet\VoltGet"
  DeleteRegKey HKCU "Software\VoltGet\VoltGet"

  ; The installer-language hint written at install time.
  DeleteRegValue SHCTX "Software\VoltGet" "InstallerLanguage"
  DeleteRegKey /ifempty SHCTX "Software\VoltGet"
  DeleteRegValue HKCU "Software\VoltGet" "InstallerLanguage"
  DeleteRegKey /ifempty HKCU "Software\VoltGet"

  voltget_hooks_done:
!macroend
