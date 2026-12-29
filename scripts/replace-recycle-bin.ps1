# 将当前用户的“回收站”打开动作重定向到 LINGSHI 回收站（仅写 HKCU，可随时用 restore-recycle-bin.ps1 撤销）
# 原理：为回收站 CLSID 增加 shell\open\command，并把默认动词设为 open。
$ErrorActionPreference = 'Stop'
$clsid = '{645FF040-5081-101B-9F08-00AA002F954E}'
$exe = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..\LINGSHI.exe')).Path
$base = "HKCU:\Software\Classes\CLSID\$clsid"
New-Item -Path "$base\shell\open\command" -Force | Out-Null
Set-ItemProperty -LiteralPath "$base\shell" -Name '(default)' -Value 'open'
Set-ItemProperty -LiteralPath "$base\shell\open\command" -Name '(default)' -Value "`"$exe`""
Write-Host '已替换：双击桌面「回收站」（或运行 shell:RecycleBinFolder）将打开' $exe
Write-Host '撤销：运行 scripts\restore-recycle-bin.ps1'