<#
.SYNOPSIS
Single-turn dispatch helper for `gemlatch delegate` on Windows PowerShell 5.1+.
#>
[CmdletBinding()]
param(
    [string]$TaskFile = '',

    [string]$TaskText = '',

    [string]$TargetDir = (Get-Location).Path,

    [ValidateSet('new', 'continue')]
    [string]$Mode = 'new',

    [ValidateSet('', 'recon', 'build', 'test', 'review')]
    [string]$Template = '',

    [string[]]$Acceptance = @(),

    [string[]]$AcceptanceNote = @(),

    [string[]]$Attach = @(),

    [switch]$AttachAny,

    [string]$AcceptanceCwd = '',

    [int]$AcceptanceTimeoutSec = 180,

    [int]$MaxAcceptanceRetries = 3,

    [int]$MaxStdoutBytes = 3072,

    [string]$ReportPath = '',

    [switch]$CrossReview,

    [string]$ReviewModel = '',

    [int]$ReviewTimeoutSec = 300,

    [switch]$FailOnReviewBlocker,

    [string]$BatchFile = '',

    [string]$Resume = '',

    [int]$MaxParallel = 0,

    [switch]$StopOnError,

    [string]$Mention = $(if ($env:GEMLATCH_MENTION) { $env:GEMLATCH_MENTION } else { 'gemlatch' }),

    [string]$TabUrl = '',

    [string]$UiMode = $env:GEMLATCH_UI_MODE,

    [string]$WebModel = '',

    [ValidateSet('auto', 'everyday', 'deep')]
    [string]$TaskReasoning,

    [string]$GemlatchBin = $env:GEMLATCH_BIN,

    [int]$TimeoutSec = 600,

    [int]$ApprovalTimeoutSec = 180,

    [int]$Port = 3006,

    [int]$CdpPort = 9222,

    [switch]$Force,

    [switch]$AllowCrossRoot,

    [switch]$AutoSwitchWorkspace,

    [switch]$CheckOnly,

    [switch]$Isolate,

    [string]$BaseRef = '',

    [switch]$ExportPatchOnly,

    [switch]$ShareCargoTarget,

    [switch]$Detach,

    [switch]$Concurrent,

    [string[]]$AllowWrite = @(),

    [string[]]$ForbidWrite = @()
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
[Console]::InputEncoding = $utf8NoBom
[Console]::OutputEncoding = $utf8NoBom
$OutputEncoding = $utf8NoBom

function Write-ErrorJson([string]$ErrorCode, [string]$Message, [hashtable]$Extra = @{}, [int]$ExitCode = 1) {
    $payload = @{
        ok        = $false
        exit_code = $ExitCode
        error     = $ErrorCode
        message   = $Message
    }
    foreach ($k in $Extra.Keys) {
        $payload[$k] = $Extra[$k]
    }
    Write-Output ($payload | ConvertTo-Json -Compress -Depth 6)
}

function Resolve-GemlatchBinary([string]$Explicit) {
    if (-not [string]::IsNullOrWhiteSpace($Explicit)) {
        if (Test-Path -LiteralPath $Explicit) {
            return (Resolve-Path -LiteralPath $Explicit).Path
        }
        return $null
    }
    $fromPath = Get-Command gemlatch -ErrorAction SilentlyContinue
    if ($fromPath) {
        return $fromPath.Source
    }
    $portable = Join-Path $PSScriptRoot '..\gemlatch.exe'
    if (Test-Path -LiteralPath $portable) {
        return (Resolve-Path -LiteralPath $portable).Path
    }
    $fallback = Join-Path $PSScriptRoot '..\target\release\gemlatch.exe'
    if (Test-Path -LiteralPath $fallback) {
        return (Resolve-Path -LiteralPath $fallback).Path
    }
    return $null
}

$binPath = Resolve-GemlatchBinary $GemlatchBin
if (-not $binPath) {
    Write-ErrorJson 'gemlatch_not_found' 'Cannot locate gemlatch binary via -GemlatchBin, $env:GEMLATCH_BIN, PATH, ..\gemlatch.exe, or ..\target\release\gemlatch.exe.'
    exit 1
}

$hasBatchFile = -not [string]::IsNullOrWhiteSpace($BatchFile)
$hasResume = -not [string]::IsNullOrWhiteSpace($Resume)
$isBatch = $hasBatchFile -or $hasResume
if (-not $isBatch -and -not [string]::IsNullOrWhiteSpace($TabUrl) -and $PSBoundParameters.ContainsKey('Mode') -and $Mode -eq 'new') {
    Write-ErrorJson 'conflicting_tab_url_mode' 'Cannot specify -Mode new together with -TabUrl; omit -Mode or use -Mode continue.' @{} 1
    exit 1
}
if ($PSBoundParameters.ContainsKey('MaxParallel') -and ($MaxParallel -lt 1 -or $MaxParallel -gt 8)) {
    Write-ErrorJson 'invalid_max_parallel' '-MaxParallel must be an integer between 1 and 8.' @{} 1
    exit 1
}
if ($Concurrent) {
    if ($isBatch) {
        Write-ErrorJson 'conflicting_concurrent_batch' '-Concurrent is for single-task delegation; use -MaxParallel with -BatchFile.' @{} 1
        exit 1
    }
    if ($Force) {
        Write-ErrorJson 'conflicting_concurrent_force' 'Cannot combine -Concurrent with -Force.' @{} 1
        exit 1
    }
    if ($Mode -eq 'continue' -or -not [string]::IsNullOrWhiteSpace($TabUrl)) {
        Write-ErrorJson 'conflicting_concurrent_mode' 'Cannot combine -Concurrent with -Mode continue or -TabUrl.' @{} 1
        exit 1
    }
}
$resolvedBatchFile = ''
$resolvedTaskFile = ''
$tempTaskFile = ''

if (-not $CheckOnly) {
    if ($hasBatchFile -and $hasResume) {
        Write-ErrorJson 'conflicting_batch_args' 'Cannot specify both -BatchFile and -Resume.' @{} 1
        exit 1
    } elseif ($hasBatchFile) {
        if (-not (Test-Path -LiteralPath $BatchFile)) {
            Write-ErrorJson 'batch_file_missing' "Batch file not found: $BatchFile" @{} 1
            exit 1
        }
        $resolvedBatchFile = (Resolve-Path -LiteralPath $BatchFile).Path
    } elseif ($hasResume) {
        # Batch checkpoint is resolved on the gateway by batch_id.
    } else {
        if ([string]::IsNullOrWhiteSpace($TaskFile)) {
            if ([string]::IsNullOrWhiteSpace($TaskText)) {
                Write-ErrorJson 'missing_task_input' 'Provide -TaskFile, -TaskText, -BatchFile, or -Resume.' @{} 1
                exit 1
            }
            $tempTaskFile = Join-Path ([System.IO.Path]::GetTempPath()) ("gemlatch-task-" + [System.Guid]::NewGuid().ToString('N') + ".md")
            [System.IO.File]::WriteAllText($tempTaskFile, $TaskText, $utf8NoBom)
            $resolvedTaskFile = $tempTaskFile
        } else {
            if (-not (Test-Path -LiteralPath $TaskFile)) {
                Write-ErrorJson 'task_file_missing' "Task file not found: $TaskFile" @{} 1
                exit 1
            }
            $resolvedTaskFile = (Resolve-Path -LiteralPath $TaskFile).Path
        }
    }
}

try {
if (-not (Test-Path -LiteralPath $TargetDir)) {
    Write-ErrorJson 'target_dir_missing' "Target directory not found: $TargetDir" @{} 1
    exit 1
}
$resolvedTargetDir = (Resolve-Path -LiteralPath $TargetDir).Path.TrimEnd('\', '/')

# Bypass system HTTP proxies for loopback /health check.
$healthUrl = "http://127.0.0.1:$Port/health"
$healthRaw = $null
try {
    if (Get-Command curl.exe -ErrorAction SilentlyContinue) {
        $healthRaw = & curl.exe --noproxy '*' -fsS --max-time 3 $healthUrl 2>$null
    } else {
        $healthRaw = (Invoke-WebRequest -UseBasicParsing -Proxy $null -Uri $healthUrl -TimeoutSec 3).Content
    }
} catch {
    $healthRaw = $null
}

if ([string]::IsNullOrWhiteSpace($healthRaw)) {
    Write-ErrorJson 'gateway_unreachable' "Cannot reach gemlatch gateway at $healthUrl" @{} 10
    exit 10
}

try {
    $health = $healthRaw | ConvertFrom-Json
} catch {
    Write-ErrorJson 'gateway_invalid_health' "Invalid JSON returned from $healthUrl" @{} 10
    exit 10
}

if ($health.status -ne 'ok') {
    Write-ErrorJson 'gateway_unhealthy' "Gateway status is '$($health.status)'" @{} 10
    exit 10
}
if (-not $health.delegate) {
    Write-ErrorJson 'delegate_disabled' 'Gateway has delegate disabled; restart with --enable-delegate.' @{} 10
    exit 10
}

$unrestrictedFs = [bool]($health.PSObject.Properties['unrestricted_fs'] -and $health.unrestricted_fs)
$fsMode = if ($health.PSObject.Properties['fs_mode'] -and -not [string]::IsNullOrWhiteSpace([string]$health.fs_mode)) {
    [string]$health.fs_mode
} elseif ($unrestrictedFs) {
    'unrestricted'
} else {
    'sandbox'
}

$gatewayRoot = [string]$health.root
$needsWorkspaceSwitch = $false
$isSubdirOfRoot = $false
if (-not [string]::IsNullOrWhiteSpace($gatewayRoot)) {
    $resolvedRoot = $gatewayRoot
    if (Test-Path -LiteralPath $gatewayRoot) {
        $resolvedRoot = (Resolve-Path -LiteralPath $gatewayRoot).Path
    }
    $resolvedRootNorm = $resolvedRoot.TrimEnd('\', '/')
    $isSubdirOfRoot = $resolvedTargetDir.StartsWith("$resolvedRootNorm\", [System.StringComparison]::OrdinalIgnoreCase) -or
        $resolvedTargetDir.StartsWith("$resolvedRootNorm/", [System.StringComparison]::OrdinalIgnoreCase)
    $isInside = $resolvedTargetDir.Equals($resolvedRootNorm, [System.StringComparison]::OrdinalIgnoreCase) -or $isSubdirOfRoot

    if (-not $isInside -and -not $unrestrictedFs) {
        if ($AutoSwitchWorkspace) {
            $needsWorkspaceSwitch = $true
        } elseif (-not $AllowCrossRoot) {
            Write-ErrorJson 'outside_gateway_root' "TargetDir '$resolvedTargetDir' is outside gateway root '$resolvedRootNorm'. Pass -AutoSwitchWorkspace or -AllowCrossRoot to override." @{
                target_dir   = $resolvedTargetDir
                gateway_root = $resolvedRootNorm
                fs_mode      = $fsMode
            } 11
            exit 11
        }
    }
}

if ($CheckOnly) {
    $okPayload = @{
        ok              = $true
        binary          = $binPath
        gateway_root    = $gatewayRoot
        target_dir      = $resolvedTargetDir
        fs_mode         = $fsMode
        unrestricted_fs = $unrestrictedFs
        will_switch     = $needsWorkspaceSwitch
        is_batch        = $isBatch
        concurrent      = [bool]$Concurrent
        mode            = $Mode
        tab_url         = $TabUrl
        template        = $Template
        ui_mode         = $UiMode
        web_model       = $WebModel
        task_reasoning  = $TaskReasoning
    }
    Write-Output ($okPayload | ConvertTo-Json -Compress -Depth 4)
    exit 0
}

if ($isBatch) {
    $baseArgs = @(
        'delegate-batch',
        $(if ($hasResume) { '--resume' } else { '--batch-file' }),
        $(if ($hasResume) { $Resume.Trim() } else { $resolvedBatchFile }),
        '--port', $Port.ToString(),
        '--cdp-port', $CdpPort.ToString(),
        '--max-stdout-bytes', $MaxStdoutBytes.ToString(),
        '--format', 'json'
    )
    if (-not [string]::IsNullOrWhiteSpace($Mention)) {
        $baseArgs += @('--mention', $Mention)
    }
    if (-not [string]::IsNullOrWhiteSpace($UiMode)) {
        $baseArgs += @('--ui-mode', $UiMode.Trim())
    }
    if ($TaskReasoning) {
        $baseArgs += @('--task-reasoning', $TaskReasoning.ToLowerInvariant())
    }
    if (-not [string]::IsNullOrWhiteSpace($WebModel)) {
        $baseArgs += @('--web-model', $WebModel.Trim())
    }
    if ($MaxParallel -gt 0) {
        $baseArgs += @('--max-parallel', $MaxParallel.ToString())
    }
    if (-not [string]::IsNullOrWhiteSpace($BaseRef)) {
        $baseArgs += @('--base-ref', $BaseRef.Trim())
    }
    if ($ExportPatchOnly) {
        $baseArgs += '--export-patch-only'
    }
    if ($ShareCargoTarget) {
        $baseArgs += '--share-cargo-target'
    }
    if ($StopOnError) {
        $baseArgs += '--stop-on-error'
    }
    if (-not [string]::IsNullOrWhiteSpace($ReportPath)) {
        $baseArgs += @('--report-path', $ReportPath.Trim())
    }
} else {
    $baseArgs = @(
        'delegate',
        '--task-file', $resolvedTaskFile,
        '--port', $Port.ToString(),
        '--cdp-port', $CdpPort.ToString(),
        '--timeout-sec', $TimeoutSec.ToString(),
        '--approval-timeout-sec', $ApprovalTimeoutSec.ToString(),
        '--max-stdout-bytes', $MaxStdoutBytes.ToString(),
        '--format', 'json'
    )

    if (-not [string]::IsNullOrWhiteSpace($TabUrl)) {
        $baseArgs += @('--continue', '--tab-url', $TabUrl.Trim())
    } elseif ($Mode -eq 'continue') {
        $baseArgs += '--continue'
    } else {
        $baseArgs += '--new-chat'
        if (-not [string]::IsNullOrWhiteSpace($Mention)) {
            $baseArgs += @('--mention', $Mention)
        }
    }

    if (-not [string]::IsNullOrWhiteSpace($Template)) {
        $baseArgs += @('--template', $Template)
    }
    foreach ($cmd in $Acceptance) {
        if (-not [string]::IsNullOrWhiteSpace($cmd)) {
            $baseArgs += @('--acceptance', $cmd)
        }
    }
    foreach ($note in $AcceptanceNote) {
        if (-not [string]::IsNullOrWhiteSpace($note)) {
            $baseArgs += @('--acceptance-note', $note)
        }
    }
    foreach ($file in $Attach) {
        if (-not [string]::IsNullOrWhiteSpace($file)) {
            $baseArgs += @('--attach', $file)
        }
    }
    if ($AttachAny) {
        $baseArgs += '--attach-any'
    }
    $effectiveAcceptanceCwd = $AcceptanceCwd.Trim()
    if ([string]::IsNullOrWhiteSpace($effectiveAcceptanceCwd) -and $Acceptance.Count -gt 0 -and $isSubdirOfRoot) {
        $effectiveAcceptanceCwd = $resolvedTargetDir.Substring($resolvedRootNorm.Length + 1).Replace('\', '/')
    }
    if (-not [string]::IsNullOrWhiteSpace($effectiveAcceptanceCwd)) {
        $baseArgs += @('--acceptance-cwd', $effectiveAcceptanceCwd)
    }
    if ($Acceptance.Count -gt 0 -or $AcceptanceTimeoutSec -ne 180) {
        $baseArgs += @('--acceptance-timeout-sec', $AcceptanceTimeoutSec.ToString())
    }
    if ($Acceptance.Count -gt 0 -or $MaxAcceptanceRetries -ne 3) {
        $baseArgs += @('--max-acceptance-retries', $MaxAcceptanceRetries.ToString())
    }
    if (-not [string]::IsNullOrWhiteSpace($ReportPath)) {
        $baseArgs += @('--report-path', $ReportPath.Trim())
    }
    if ($CrossReview) {
        $baseArgs += '--cross-review'
    }
    if (-not [string]::IsNullOrWhiteSpace($ReviewModel)) {
        $baseArgs += @('--review-model', $ReviewModel.Trim())
    }
    if ($CrossReview -or $ReviewTimeoutSec -ne 300) {
        $baseArgs += @('--review-timeout-sec', $ReviewTimeoutSec.ToString())
    }
    if ($FailOnReviewBlocker) {
        $baseArgs += '--fail-on-review-blocker'
    }
    if ($Isolate) {
        $baseArgs += '--isolate'
    }
    if (-not [string]::IsNullOrWhiteSpace($BaseRef)) {
        $baseArgs += @('--base-ref', $BaseRef)
    }
    if ($ExportPatchOnly) {
        $baseArgs += '--export-patch-only'
    }
    if ($ShareCargoTarget) {
        $baseArgs += '--share-cargo-target'
    }
    if ($Detach) {
        $baseArgs += '--detach'
    }
    if ($Concurrent) {
        $baseArgs += '--concurrent'
    }
    foreach ($glob in $AllowWrite) {
        if (-not [string]::IsNullOrWhiteSpace($glob)) {
            $baseArgs += @('--allow-write', $glob)
        }
    }
    foreach ($glob in $ForbidWrite) {
        if (-not [string]::IsNullOrWhiteSpace($glob)) {
            $baseArgs += @('--forbid-write', $glob)
        }
    }
    if (-not [string]::IsNullOrWhiteSpace($UiMode)) {
        $baseArgs += @('--ui-mode', $UiMode.Trim())
    }
    if ($TaskReasoning) {
        $baseArgs += @('--task-reasoning', $TaskReasoning.ToLowerInvariant())
    }
    if (-not [string]::IsNullOrWhiteSpace($WebModel)) {
        $baseArgs += @('--web-model', $WebModel.Trim())
    }
    if ($Force) {
        $baseArgs += '--force'
    }
    if ($needsWorkspaceSwitch) {
        $baseArgs += @('--workspace', $resolvedTargetDir)
    }
}

function Format-WindowsArg([string]$Arg) {
    if ($null -eq $Arg -or $Arg -eq '') { return '""' }
    if ($Arg -notmatch '[\s"]') { return $Arg }
    $sb = New-Object System.Text.StringBuilder
    [void]$sb.Append('"')
    $backslashes = 0
    for ($i = 0; $i -lt $Arg.Length; $i++) {
        $ch = $Arg[$i]
        if ($ch -eq '\') {
            $backslashes++
        } elseif ($ch -eq '"') {
            if ($backslashes -gt 0) {
                [void]$sb.Append('\', $backslashes * 2)
                $backslashes = 0
            }
            [void]$sb.Append('\"')
        } else {
            if ($backslashes -gt 0) {
                [void]$sb.Append('\', $backslashes)
                $backslashes = 0
            }
            [void]$sb.Append($ch)
        }
    }
    if ($backslashes -gt 0) {
        [void]$sb.Append('\', $backslashes * 2)
    }
    [void]$sb.Append('"')
    return $sb.ToString()
}

function Invoke-DelegateOnce([string[]]$CmdArgs) {
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $binPath
    $psi.Arguments = (($CmdArgs | ForEach-Object { Format-WindowsArg $_ }) -join ' ')
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true
    $psi.StandardOutputEncoding = $utf8NoBom
    $psi.StandardErrorEncoding = $utf8NoBom

    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    [void]$proc.Start()
    $outTask = $proc.StandardOutput.ReadToEndAsync()
    $errTask = $proc.StandardError.ReadToEndAsync()
    $proc.WaitForExit()
    $stdout = $outTask.GetAwaiter().GetResult()
    $stderr = $errTask.GetAwaiter().GetResult()
    $code = $proc.ExitCode
    $proc.Dispose()

    return @{
        Code   = $code
        Stdout = $stdout
        Stderr = $stderr
    }
}

if ($isBatch -and $needsWorkspaceSwitch) {
    $wsRes = Invoke-DelegateOnce @('workspace', 'set', $resolvedTargetDir, '--port', $Port.ToString())
    if ($wsRes.Code -ne 0) {
        $wsDetail = if (-not [string]::IsNullOrWhiteSpace($wsRes.Stderr)) { $wsRes.Stderr.Trim() } else { $wsRes.Stdout.Trim() }
        Write-ErrorJson 'workspace_switch_failed' "Failed to switch workspace to '$resolvedTargetDir': $wsDetail" @{
            target_dir = $resolvedTargetDir
        } 11
        exit 11
    }
}

$res = Invoke-DelegateOnce $baseArgs
# Retry once on a foreground new-chat cold-start input box timeout.
if (-not $isBatch -and -not $Detach -and ($res.Code -eq 1 -or $res.Code -eq 12) -and $Mode -eq 'new' -and [string]::IsNullOrWhiteSpace($TabUrl) -and $res.Stderr -match 'input box did not become ready within \d+s') {
    Start-Sleep -Seconds 2
    $res = Invoke-DelegateOnce $baseArgs
}

if (-not [string]::IsNullOrWhiteSpace($res.Stderr)) {
    [Console]::Error.WriteLine($res.Stderr.TrimEnd())
}
if (-not [string]::IsNullOrWhiteSpace($res.Stdout)) {
    Write-Output $res.Stdout.TrimEnd()
}
exit $res.Code
} finally {
    if (-not [string]::IsNullOrWhiteSpace($tempTaskFile) -and (Test-Path -LiteralPath $tempTaskFile)) {
        Remove-Item -LiteralPath $tempTaskFile -Force -ErrorAction SilentlyContinue
    }
}
