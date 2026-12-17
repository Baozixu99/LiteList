#requires -Version 7.4
[CmdletBinding()]
param(
    [ValidatePattern('^\d+\.\d+\.\d+$')][string]$FromVersion = '0.7.0',
    [ValidatePattern('^\d+\.\d+\.\d+$')][string]$ToVersion = '1.0.0'
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$target = (Get-Item -LiteralPath ([IO.Path]::GetTempPath())).FullName
$dist = Join-Path $root 'dist'
$leaf = 'zip-compat-' + [guid]::NewGuid().ToString('N')
$work = (New-Item -ItemType Directory -Path (Join-Path $target $leaf)).FullName
$dataDir = (New-Item -ItemType Directory -Path (Join-Path $work 'isolated')).FullName
$diagnostic = Join-Path $dataDir 'startup-diagnostics.txt'
$state = Join-Path $dataDir 'state.json'
$profileArgs = @('--data-dir',('"' + $dataDir + '"'))
$create = @{request_id='compatibility-request'; text='兼容性验证 ✅'; priority='high'; tags=@('自动化')}

function Assert-LiteListCompatibility([bool]$Ok,[string]$Message) {
    if (!$Ok) {throw "Compatibility check failed. $Message"}
}
function Invoke-LiteListCompatibility([string]$Method,[string]$Path,[hashtable]$Payload,[int]$Expected=200) {
    $options = @{
        Uri="$base/$Path"; Method=$Method; Headers=@{Authorization="Bearer $secret"}
        SkipHttpErrorCheck=$true; StatusCodeVariable='received'; TimeoutSec=10; NoProxy=$true; MaximumRedirection=0
    }
    if ($null -ne $Payload) {
        $options.ContentType='application/json; charset=utf-8'
        $options.Body = [Text.Encoding]::UTF8.GetBytes(($Payload | ConvertTo-Json -Depth 8 -Compress))
    }
    $result = Invoke-RestMethod @options
    Assert-LiteListCompatibility ($received -eq $Expected -and $result.success -eq ($Expected -eq 200)) "$Method $Path returned $received, expected $Expected"
    if ($null -ne $Payload -and $Expected -eq 200) {
        Assert-LiteListCompatibility ($result.state -eq 'saved' -and $result.request_id -eq $Payload.request_id) 'Write not persisted'
    }
    return $result
}
function Read-LiteListCompatibilityEvent([string]$Since='') {
    $handler=[Net.Http.HttpClientHandler]::new()
    $handler.UseProxy=$false
    $handler.AllowAutoRedirect=$false
    $client=[Net.Http.HttpClient]::new($handler)
    $client.Timeout=[TimeSpan]::FromSeconds(6)
    $client.DefaultRequestHeaders.Authorization=[Net.Http.Headers.AuthenticationHeaderValue]::new('Bearer',$secret)
    if ($Since) { $client.DefaultRequestHeaders.Add('Last-Event-ID',$Since) }
    $response=$null
    $reader=$null
    try {
        $response=$client.GetAsync("$base/events",[Net.Http.HttpCompletionOption]::ResponseHeadersRead).GetAwaiter().GetResult()
        Assert-LiteListCompatibility ($response.IsSuccessStatusCode -and $response.Content.Headers.ContentType.MediaType -eq 'text/event-stream') 'SSE setup'
        $reader=[IO.StreamReader]::new($response.Content.ReadAsStream(),[Text.Encoding]::UTF8)
        $entry=@{}
        for ($lineNo=0;$lineNo -lt 10;$lineNo++) {
            $line=$reader.ReadLineAsync().WaitAsync([TimeSpan]::FromSeconds(4)).GetAwaiter().GetResult()
            if ([string]::IsNullOrEmpty($line)) {break}
            if ($line -match '^(id|event|data): *(.*)$') { $entry[$Matches[1]]=$Matches[2] }
        }
        Assert-LiteListCompatibility ($entry.ContainsKey('id') -and $entry.ContainsKey('event') -and $entry.ContainsKey('data')) 'Invalid event frame'
        return $entry
    } finally {
        if ($null -ne $reader) { $reader.Dispose() }
        if ($null -ne $response) { $response.Dispose() }
        $client.Dispose()
    }
}
try {
    foreach ($stage in 'before','after') {
        $version=if ($stage -eq 'before') {$FromVersion} else {$ToVersion}
        $zip=Join-Path $dist "LiteList-$version-windows-x64.zip"
        $sha=(Get-Content -LiteralPath "$zip.sha256" -Raw).Split(' ')[0]
        Assert-LiteListCompatibility ($sha -eq (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash) "ZIP hash for $version"
        $bin=Join-Path $work $stage
        Expand-Archive -LiteralPath $zip -DestinationPath $bin
        $exe=Get-Item -LiteralPath (Join-Path $bin 'LiteList.exe')
        Assert-LiteListCompatibility ($exe.VersionInfo.ProductVersion -eq $version) 'ZIP version resource mismatch'
        if (Test-Path -LiteralPath $diagnostic) { Remove-Item -LiteralPath $diagnostic }
        $secret=[Convert]::ToHexString([Security.Cryptography.RandomNumberGenerator]::GetBytes(32))
        $launch=$profileArgs + @('--test-window','--http-port','0','--http-access','write','--http-events')
        $app=Start-Process -FilePath $exe.FullName -ArgumentList $launch -WindowStyle Hidden -Environment @{LITELIST_HTTP_TOKEN=$secret} -PassThru
        try {
            $port=0
            $deadline=(Get-Date).AddSeconds(10)
            do {
                if ($app.HasExited) {throw 'Isolated LiteList exited before publishing its HTTP port'}
                if ((Test-Path -LiteralPath $diagnostic) -and (Get-Content -LiteralPath $diagnostic -Raw) -match '\bhttp_port=(\d+)') {
                    $port=[int]$Matches[1]
                    break
                }
                Start-Sleep -Milliseconds 70
            } until ((Get-Date) -gt $deadline)
            Assert-LiteListCompatibility ($port -gt 0) 'Missing HTTP port'
            $base="http://127.0.0.1:$port/api/v1"
            if ($stage -eq 'before') {
                $start=Read-LiteListCompatibilityEvent
                Assert-LiteListCompatibility ($start.event -eq 'ready') 'Missing initial SSE ready'
                $created=Invoke-LiteListCompatibility POST tasks $create
                $taskId=$created.data.ids[0]
                $oldTask=(Invoke-LiteListCompatibility GET "tasks/$taskId").data.task
                $oldEvent=Read-LiteListCompatibilityEvent $start.id
                $message=$oldEvent.data | ConvertFrom-Json
                Assert-LiteListCompatibility ($oldEvent.event -eq 'change' -and $message.type -eq 'task_created' -and $message.id -eq $taskId) 'Task creation event'
            } else {
                $task=(Invoke-LiteListCompatibility GET "tasks/$taskId").data.task
                Assert-LiteListCompatibility ($task.text -eq $create.text -and $task.source -eq 'http' -and $task.tags[0] -eq $create.tags[0] -and $task.priority -eq 'high') 'Imported task fields'
                $oldAgain=Read-LiteListCompatibilityEvent $start.id
                Assert-LiteListCompatibility ($oldAgain.id -eq $oldEvent.id -and $oldAgain.event -eq 'change' -and $oldAgain.data -eq $oldEvent.data) 'Event cursor replay after restart'
                $retry=Invoke-LiteListCompatibility POST tasks $create
                Assert-LiteListCompatibility ($retry.replayed -and $retry.data.ids[0] -eq $taskId) 'Request replay after restart'
                $stale=Invoke-LiteListCompatibility PATCH "tasks/$taskId" @{expected_revision=$oldTask.revision;request_id='stale';text='do not save'} 409
                Assert-LiteListCompatibility ($stale.error.code -eq 'revision_conflict') 'Stale revision accepted'
                $write=Invoke-LiteListCompatibility POST "tasks/$taskId/complete" @{expected_revision=$task.revision;request_id='compatibility-complete'}
                $latest=Read-LiteListCompatibilityEvent $oldEvent.id
                $change=$latest.data | ConvertFrom-Json
                Assert-LiteListCompatibility (!$write.replayed -and $latest.event -eq 'change' -and $latest.id -ne $oldEvent.id -and $change.type -eq 'task_completed' -and $change.id -eq $taskId) 'No incremental event after resumed write'
            }
        } finally {
            if (!$app.HasExited) {
                $null=Start-Process -FilePath $exe.FullName -ArgumentList ($profileArgs+@('--quit')) -WindowStyle Hidden -Wait
                if (!$app.WaitForExit(9000)) { $app.Kill(); $app.WaitForExit(); throw 'Isolated test did not exit normally' }
                Assert-LiteListCompatibility ($app.ExitCode -eq 0) 'Unexpected exit code'
            }
        }
        $raw=Get-Content -LiteralPath $state -Raw -Encoding utf8
        $doc=$raw | ConvertFrom-Json -Depth 40
        Assert-LiteListCompatibility (!$raw.Contains($secret) -and $doc.version -eq 5 -and $doc.tasks.Count -eq 1 -and $doc.agent_receipts[0].request_id -eq $create.request_id) 'Saved document integrity'
        if ($stage -eq 'before') {
            Assert-LiteListCompatibility ($doc.events.sequence -eq 1 -and $doc.agent_receipts.Count -eq 1) 'Initial event journal'
            $epoch=$doc.events.epoch
        } else {
            Assert-LiteListCompatibility ($doc.events.epoch -eq $epoch -and $doc.events.sequence -eq 2 -and $doc.agent_receipts.Count -eq 2 -and $null -ne $doc.tasks[0].completed_at) 'Saved SSE continuity, replay idempotency or completion'
        }
        Write-Output "$stage $version ZIP OK, stored $($doc.events.sequence) events and $($doc.agent_receipts.Count) request receipts"
    }
    Write-Output "PASS $FromVersion -> $ToVersion. Task metadata, request replay, old revision rejection, event replay, subsequent writes and subscription continuity."
} finally {
    $cleanup=Get-Item -LiteralPath $work
    if ($cleanup.FullName -ne (Join-Path $target $leaf) -or $cleanup.Name -ne $leaf -or $cleanup.LinkType) { throw 'Refusing cleanup for unexpected path' }
    Remove-Item -LiteralPath $cleanup.FullName -Recurse -Force
}
