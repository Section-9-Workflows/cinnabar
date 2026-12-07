param([string]$Root = (Split-Path -Parent $MyInvocation.MyCommand.Path))
$ErrorActionPreference = 'Stop'
Remove-Item -LiteralPath (Join-Path $Root 'survival.enabled') -Force -ErrorAction SilentlyContinue
