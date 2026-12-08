<#
.SYNOPSIS
  端到端 Agent 示例：导入 Word 文档 → 生成参数文件 → 渲染预览 → 导出 PDF。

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
$bgDir = (Join-Path $repo "backgrounds")
$background = (Resolve-Path (Join-Path $bgDir "A4纯白.webp")).Path
$font = (Resolve-Path $Font).Path
$docx = (Resolve-Path $Docx).Path

function Invoke-Cli {
    param([string[]]$CliArgs)
    cargo run -q --manifest-path (Join-Path $repo "Cargo.toml") -p handwrite-sim-cli -- @CliArgs
    if ($LASTEXITCODE -ne 0) { throw "CLI 失败（退出码 $LASTEXITCODE）" }
}

# 1) 导入 Word 正文，并直接写出一份可用的参数文件（--out-params）
$paramsPath = Join-Path $outDir "params.json"
Invoke-Cli -CliArgs @(
    "import-docx", "--input", $docx,
    "--font", $font, "--background", $background,
    "--out-params", $paramsPath,
    "--allow-read", $docDir,
    "--allow-write", $outDir
) | Out-Null

# 2) 渲染预览 + 导出 PDF
$policy = @(
    "--allow-read", $fontDir,
    "--allow-read", $bgDir,
    "--allow-write", $outDir
)
Invoke-Cli -CliArgs (@("render", "--params", $paramsPath, "--out", (Join-Path $outDir "preview")) + $policy)
Invoke-Cli -CliArgs (@("export-pdf", "--params", $paramsPath, "--out", (Join-Path $outDir "out.pdf")) + $policy)

Write-Host "完成：$outDir"
