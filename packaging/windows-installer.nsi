; 桌面提醒 Windows 安装程序。由 packaging/windows-installer.sh 调用 makensis 构建。
; 装到用户目录,不需要管理员权限。可以静默安装:setup.exe /S
Unicode true

!ifndef VERSION
    !define VERSION "0.0.0"
!endif
!ifndef APP_EXE
    !define APP_EXE "..\target\release\reminder-desktop.exe"
!endif
!ifndef OUT_FILE
    !define OUT_FILE "..\dist\reminder-desktop-${VERSION}-windows-x86_64-setup.exe"
!endif

!define APP_NAME "桌面提醒"
!define APP_NAME_EN "Reminder Desktop"
!define APP_ID "ReminderDesktop"

Name "${APP_NAME}"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\${APP_ID}"
RequestExecutionLevel user
SetCompressor /SOLID lzma

; 图标要在包含 MUI2.nsh 之前定义,否则不生效
!define MUI_ICON "windows-installer.ico"
!define MUI_UNICON "windows-installer.ico"

!include "MUI2.nsh"

!define MUI_FINISHPAGE_RUN "$INSTDIR\reminder-desktop.exe"
!define MUI_FINISHPAGE_RUN_TEXT "启动 ${APP_NAME}"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "SimpChinese"

Section "Install"
    SetOutPath "$INSTDIR"
    File "${APP_EXE}"
    File /nonfatal "windows-installer.ico"

    WriteUninstaller "$INSTDIR\uninstall.exe"

    CreateDirectory "$SMPROGRAMS\${APP_NAME}"
    CreateShortcut "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk" \
        "$INSTDIR\reminder-desktop.exe" "" "$INSTDIR\windows-installer.ico"
    CreateShortcut "$DESKTOP\${APP_NAME}.lnk" \
        "$INSTDIR\reminder-desktop.exe" "" "$INSTDIR\windows-installer.ico"

    ; 「应用和功能」里的卸载入口
    WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_ID}" \
        "DisplayName" "${APP_NAME} (${APP_NAME_EN})"
    WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_ID}" \
        "DisplayVersion" "${VERSION}"
    WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_ID}" \
        "DisplayIcon" "$INSTDIR\windows-installer.ico"
    WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_ID}" \
        "UninstallString" "$INSTDIR\uninstall.exe"
    WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_ID}" \
        "NoModify" 1
    WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_ID}" \
        "NoRepair" 1
SectionEnd

Section "Uninstall"
    Delete "$INSTDIR\reminder-desktop.exe"
    Delete "$INSTDIR\windows-installer.ico"
    Delete "$INSTDIR\uninstall.exe"
    RMDir "$INSTDIR"

    Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
    RMDir "$SMPROGRAMS\${APP_NAME}"
    Delete "$DESKTOP\${APP_NAME}.lnk"

    DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_ID}"
SectionEnd
