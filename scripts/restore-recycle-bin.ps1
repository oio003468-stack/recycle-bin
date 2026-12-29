# 撤销“回收站被替换为 LINGSHI”的设置：删除 HKCU 下对回收站 CLSID 的覆盖，恢复 Windows 默认回收站窗口
$ErrorActionPreference = 'Stop'
$clsid = '{645FF040-5081-101B-9F08-00AA002F954E}'
$base = "HKCU:\Software\Classes\CLSID\$clsid"
if (Test-Path -LiteralPath $base) {
    Remove-Item -LiteralPath $base -Recurse -Force
    Write-Host '已撤销：双击桌面「回收站」将重新打开 Windows 自带的回收站窗口'
} else {
    Write-Host '未发现替换设置（HKCU 下没有回收站 CLSID 覆盖），无需撤销'
}