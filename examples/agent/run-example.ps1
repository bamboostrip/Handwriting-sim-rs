<#
.SYNOPSIS
  端到端 Agent 示例：导入 Word 文档 → 合并参数 → 渲染预览 → 导出 PDF。

.EXAMPLE
  .\run-example.ps1 -Font C:\Windows\Fonts\simkai.ttf -Docx D:\docs\作业.docx -Out D:\agent-out
#>
param(
    [Parameter(Mandatory = $true)][string]$Font,
    [Parameter(Mandatory = $true)][string]$Docx,
    [string]$Out = "agent-out"
)

$ErrorActionPreference = "Stop"
$repo = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
$outDir = (New-Item -ItemType Directory -Force -Path $Out).FullName
$fontDir = (Resolve-Path (Split-Path -Parent $Font)).Path
$docDir = (Resolve-Path (Split-Path -Parent $Docx)).Path
$background = (Resolve-Path (Join-Path $repo "backgrounds\A4纯白.webp")).Path

function Invoke-Cli {
    param([string[]]$CliArgs)
    cargo run -q --manifest-path (Join-Path $repo "Cargo.toml") -p handwrite-sim-cli -- @CliArgs
    if ($LASTEXITCODE -ne 0) { throw "CLI 失败（退出码 $LASTEXITCODE）" }
}

# 1) 导入 Word 正文（文字路径）
$importJson = Invoke-Cli -CliArgs @(
    "import-docx", "--input", (Resolve-Path $Docx).Path,
    "--allow-read", $docDir
)
$import = $importJson | ConvertFrom-Json

# 2) 合并参数：文档段落 + 字体 + 背景
$params = Get-Content (Join-Path $PSScriptRoot "params.example.json") -Raw | ConvertFrom-Json
$params.fontPath = (Resolve-Path $Font).Path
$params.backgroundPath = $background
$params.text = ""
$params.paragraphs = $import.paragraphs
$tmpParams = Join-Path $outDir "params.json"
[System.IO.File]::WriteAllText($tmpParams, ($params | ConvertTo-Json -Depth 20))

$policy = @(
    "--allow-read", $fontDir,
    "--allow-read", (Join-Path $repo "backgrounds"),
    "--allow-write", $outDir
)

# 3) 渲染预览 + 导出 PDF
Invoke-Cli -CliArgs (@("render", "--params", $tmpParams, "--out", (Join-Path $outDir "preview")) + $policy)
Invoke-Cli -CliArgs (@("export-pdf", "--params", $tmpParams, "--out", (Join-Path $outDir "out.pdf")) + $policy)

Write-Host "完成：$outDir"
