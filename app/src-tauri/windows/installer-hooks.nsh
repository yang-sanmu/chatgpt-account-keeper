; Doppel 品牌的 NSIS 安装钩子。
;
; productName 必须保持 "ChatGPT Account Keeper"：它决定安装目录和卸载注册表键，
; 改了会让旧版原地升级装到新目录（见 README「固定发行标识」）。Tauri 模板用
; productName 命名快捷方式，所以这里在安装后把快捷方式和「添加或删除程序」里的
; 显示名改成 Doppel，卸载时再把改名后的快捷方式删掉。
;
; 宏体在 installer.nsi 里展开时才求值，那时 IsShortcutTarget / UnpinShortcut 宏、
; $ShortcutTargetMatches / $UpdateMode 变量和 PRODUCTNAME 等定义都已存在。
; IsShortcutTarget 会改写 $0-$3，与模板自身的用法一致。

!define DOPPEL_DISPLAY_NAME "Doppel"

; Rename / Delete 只改文件系统，不会通知资源管理器。开始菜单的索引会自己重新扫描，
; 桌面图标却会一直显示缓存里的旧名，要手动刷新才会变。这里改完后主动通知一次。
; SHCNE_RENAMEITEM = 0x2，SHCNE_DELETE = 0x4，SHCNF_PATHW = 0x5（Unicode 路径）。
!macro DOPPEL_NOTIFY_RENAMED old new
  System::Call 'shell32::SHChangeNotify(i 0x00000002, i 0x0005, w "${old}", w "${new}")'
!macroend

!macro DOPPEL_NOTIFY_DELETED path
  System::Call 'shell32::SHChangeNotify(i 0x00000004, i 0x0005, w "${path}", p 0)'
!macroend

; 把 dir 下指向本程序的旧名快捷方式改成 Doppel.lnk。
; 只处理目标是本安装目录主程序的快捷方式；已有 Doppel.lnk 时删除旧的，避免出现两个。
!macro DOPPEL_MIGRATE_SHORTCUT dir
  ${If} ${FileExists} "${dir}\${PRODUCTNAME}.lnk"
    !insertmacro IsShortcutTarget "${dir}\${PRODUCTNAME}.lnk" "$INSTDIR\${MAINBINARYNAME}.exe"
    Pop $ShortcutTargetMatches
    ${If} $ShortcutTargetMatches = 1
      ClearErrors
      ${If} ${FileExists} "${dir}\${DOPPEL_DISPLAY_NAME}.lnk"
        Delete "${dir}\${PRODUCTNAME}.lnk"
        !insertmacro DOPPEL_NOTIFY_DELETED "${dir}\${PRODUCTNAME}.lnk"
      ${Else}
        Rename "${dir}\${PRODUCTNAME}.lnk" "${dir}\${DOPPEL_DISPLAY_NAME}.lnk"
        !insertmacro DOPPEL_NOTIFY_RENAMED "${dir}\${PRODUCTNAME}.lnk" "${dir}\${DOPPEL_DISPLAY_NAME}.lnk"
      ${EndIf}
      ClearErrors
    ${EndIf}
  ${EndIf}
!macroend

; 删除 dir 下指向本程序的 Doppel.lnk（卸载用）。
!macro DOPPEL_REMOVE_SHORTCUT dir
  ${If} ${FileExists} "${dir}\${DOPPEL_DISPLAY_NAME}.lnk"
    !insertmacro IsShortcutTarget "${dir}\${DOPPEL_DISPLAY_NAME}.lnk" "$INSTDIR\${MAINBINARYNAME}.exe"
    Pop $ShortcutTargetMatches
    ${If} $ShortcutTargetMatches = 1
      !insertmacro UnpinShortcut "${dir}\${DOPPEL_DISPLAY_NAME}.lnk"
      Delete "${dir}\${DOPPEL_DISPLAY_NAME}.lnk"
      !insertmacro DOPPEL_NOTIFY_DELETED "${dir}\${DOPPEL_DISPLAY_NAME}.lnk"
    ${EndIf}
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTINSTALL
  ; 只改显示名，注册表键名（UNINSTKEY）不变，升级和卸载照常定位到同一安装。
  WriteRegStr SHCTX "${UNINSTKEY}" "DisplayName" "${DOPPEL_DISPLAY_NAME}"

  !insertmacro DOPPEL_MIGRATE_SHORTCUT "$SMPROGRAMS"
  !insertmacro DOPPEL_MIGRATE_SHORTCUT "$DESKTOP"
  !if "${STARTMENUFOLDER}" != ""
    !insertmacro DOPPEL_MIGRATE_SHORTCUT "$SMPROGRAMS\$AppStartMenuFolder"
  !endif
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ; 更新时会以 /UPDATE 调用旧卸载程序，这时必须保留快捷方式。
  ${If} $UpdateMode <> 1
    !insertmacro DOPPEL_REMOVE_SHORTCUT "$SMPROGRAMS"
    !insertmacro DOPPEL_REMOVE_SHORTCUT "$DESKTOP"
    !if "${STARTMENUFOLDER}" != ""
      !insertmacro MUI_STARTMENU_GETFOLDER Application $AppStartMenuFolder
      !insertmacro DOPPEL_REMOVE_SHORTCUT "$SMPROGRAMS\$AppStartMenuFolder"
    !endif
  ${EndIf}
!macroend
