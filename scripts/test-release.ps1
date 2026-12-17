#requires -Version 7.0
# Runs binaries from a trusted distribution against a fresh, isolated desktop.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Archive,
    [switch]$RequireSignature,
    [ValidatePattern('^[0-9A-Fa-f]{40}$')][string]$SignThumbprint
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$archiveFile = Get-Item -LiteralPath $Archive
if ($archiveFile.Name -cnotmatch '^LiteList-(\d+\.\d+\.\d+)-windows-x64\.zip$') {
    throw 'Expected LiteList-<version>-windows-x64.zip'
}
$version = $Matches[1]
$schema = if ([version]$version -ge [version]'0.7.0') { 5 } else { 4 }
$hash = (Get-FileHash -LiteralPath $archiveFile.FullName -Algorithm SHA256).Hash
$checksum = (Get-Content -Raw -LiteralPath "$($archiveFile.FullName).sha256").Trim()
if ($checksum -ne "$hash  $($archiveFile.Name)") { throw 'Archive SHA-256 or filename mismatch.' }

function New-LiteListTestProcess([string]$Program, [string[]]$Arguments) {
    $info = [Diagnostics.ProcessStartInfo]::new((Join-Path $bin $Program))
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.WindowStyle = 'Hidden'
    $info.WorkingDirectory = $bin
    foreach ($key in @($info.Environment.Keys)) {
        if ($key -like 'LITELIST_*') { [void]$info.Environment.Remove($key) }
    }
    foreach ($arg in (@('--data-dir', $data) + $Arguments)) { $info.ArgumentList.Add($arg) }
    $info
}

function Invoke-LiteListTestProcess([string]$Program, [string[]]$Arguments, [string]$Lines) {
    $info = New-LiteListTestProcess $Program $Arguments
    $info.RedirectStandardOutput = $true
    $info.StandardOutputEncoding = [Text.UTF8Encoding]::new($false, $true)
    if ($Lines) {
        $info.RedirectStandardInput = $true
        $info.StandardInputEncoding = [Text.UTF8Encoding]::new($false)
    }
    $process = [Diagnostics.Process]::Start($info)
    try {
        $read = $process.StandardOutput.ReadToEndAsync()
        if ($Lines) {
            $process.StandardInput.WriteLine($Lines)
            $process.StandardInput.Close()
        }
        if (!$process.WaitForExit(30000)) { throw "Timed out waiting for $Program" }
        $text = $read.GetAwaiter().GetResult().Trim()
        if ($process.ExitCode -ne 0) { throw "$Program failed. $text" }
        if ($text) { $text -split '\r?\n' | ForEach-Object { ConvertFrom-Json -InputObject $_ } }
    } finally {
        if (!$process.HasExited) { $process.Kill(); $process.WaitForExit() }
        $process.Dispose()
    }
}

# Keep a separate record of the public inputs so the smoke test also catches
# an accidental schema change shared by both generations of the MCP server.
function Test-LiteListToolInputs($Tool) {
    $edit = 'expected_revision id request_id'
    $claim = 'claim_token ' + $edit
    $page = 'limit offset query'
    $taskFilter = "$page status tag priority"
    $contract = @{
        list_tasks = @('', $taskFilter)
        search_tasks = @('query', 'limit offset status tag priority')
        get_task = @('id', '')
        create_task = @('request_id text', 'priority tags')
        create_tasks = @('request_id tasks', 'priority tags')
        update_task = @($edit, 'priority tags text')
        complete_task = @($edit, '')
        reopen_task = @($edit, '')
        delete_task = @($edit, '')
        restore_task = @($edit, '')
        list_notes = @('', $page)
        search_notes = @('query', 'limit offset')
        get_note = @('id', 'limit offset')
        create_note = @('request_id title', 'body')
        update_note = @($edit, 'title body')
        append_note = @("$edit text", '')
        list_reminders = @('', 'before limit offset')
        set_reminder = @("$edit due_at", 'early_at early_note')
        cancel_reminder = @($edit, '')
        get_today_summary = @('', '')
        list_agent_tasks = @('', 'assignee limit offset status')
        claim_task = @("$claim assignee", 'lease_seconds')
        update_progress = @("$claim progress", 'message')
        report_blocker = @("$claim message", '')
        submit_result = @("$claim result", '')
        request_review = @($claim, '')
        release_task = @($claim, '')
    }
    $required, $optional = $contract[$Tool.name]
    $schema = $Tool.inputSchema
    $expected = ($required.Split(' ', [StringSplitOptions]::RemoveEmptyEntries) | Sort-Object) -join ' '
    if ($schema.type -cne 'object' -or ($schema.required | Sort-Object) -join ' ' -cne $expected) {
        throw "Required arguments changed for $($Tool.name)"
    }
    foreach ($key in "$required $optional".Split(' ', [StringSplitOptions]::RemoveEmptyEntries)) {
        $type = if ($key -in 'limit','offset','due_at','early_at','before','lease_seconds','progress') {
            'integer'
        } elseif ($key -in 'tags','tasks') { 'array' } else { 'string' }
        $property = $schema.properties.psobject.Properties[$key]
        if (!$property -or $property.Name -cne $key -or $property.Value.type -cne $type) {
            throw "Missing or incompatible input $($Tool.name).$key"
        }
    }
}

function Test-LiteListMcp([switch]$ReadOnly) {
    $flags = @()
    if ($ReadOnly) { $flags += '--read-only' }
    $meta = @{
        'io.modelcontextprotocol/protocolVersion' = '2026-07-28'
        'io.modelcontextprotocol/clientCapabilities' = @{}
    }
    $requests = @(
        @{jsonrpc='2.0'; id=1; method='server/discover'; params=@{_meta=$meta}}
        @{jsonrpc='2.0'; id=2; method='tools/list'; params=@{_meta=$meta}}
        @{jsonrpc='2.0'; id=3; method='tools/call'; params=@{_meta=$meta; name='list_tasks'; arguments=@{}}}
        @{jsonrpc='2.0'; id=4; method='initialize'; params=@{protocolVersion='2025-11-25'; clientInfo=@{name='smoke';version='1'}; capabilities=@{}}}
        @{jsonrpc='2.0'; method='notifications/initialized'}
        @{jsonrpc='2.0'; id=5; method='tools/list'}
        @{jsonrpc='2.0'; id=6; method='tools/call'; params=@{name='create_task'; arguments=@{text='disabled';request_id='deny'}}}
    )
    $lines = ($requests | ForEach-Object { ConvertTo-Json -InputObject $_ -Depth 8 -Compress }) -join [Environment]::NewLine
    $replies = @(Invoke-LiteListTestProcess 'LiteList-MCP.exe' $flags $lines)
    if ($replies.Count -ne 6 -or ($replies.id -join ',') -ne '1,2,3,4,5,6') { throw 'Unexpected MCP replies.' }
    $reads = 'list_tasks','search_tasks','get_task','list_notes','search_notes','get_note','list_reminders','get_today_summary','list_agent_tasks'
    $expected = $reads
    if (!$ReadOnly) {
        $expected += 'create_task','create_tasks','update_task','complete_task','reopen_task','delete_task','restore_task',
            'create_note','update_note','append_note','set_reminder','cancel_reminder','claim_task','update_progress',
            'report_blocker','submit_result','request_review','release_task'
    }
    foreach ($index in 0,1) {
        $result = $replies[$index].result
        if ($result._meta.'io.modelcontextprotocol/serverInfo'.version -ne $version -or
            $result.cacheScope -ne 'private' -or $result.ttlMs -ne 0) { throw 'MCP discovery metadata changed.' }
    }
    if ($replies[3].result.protocolVersion -ne '2025-11-25' -or $replies[3].result.serverInfo.version -ne $version) {
        throw 'Legacy MCP initialization failed.'
    }
    foreach ($index in 1,4) {
        $catalog = $replies[$index].result.tools
        if (Compare-Object -ReferenceObject $expected -DifferenceObject $catalog.name -CaseSensitive) {
            throw 'Unexpected MCP tools.'
        }
        foreach ($tool in $catalog) {
            if ($tool.annotations.readOnlyHint -ne ($tool.name -cin $reads)) { throw "Incorrect tool annotation for $($tool.name)" }
            Test-LiteListToolInputs $tool
        }
    }
    $listed = $replies[2].result.structuredContent
    if (!$listed.success -or $listed.data.tasks.Count -ne 1 -or $listed.data.tasks[0].text -cne $taskText) {
        throw 'MCP did not return the CLI task.'
    }
    if ($ReadOnly) {
        if ($replies[5].error.code -ne -32602) { throw 'Read-only MCP accepted a write.' }
    } elseif ($replies[5].result.structuredContent.error.code -ne 'permission_denied') {
        throw 'Desktop read-only permissions were not enforced.'
    }
}

function Test-LiteListSession([bool]$Restarted) {
    $ready = Join-Path $data 'startup-diagnostics.txt'
    if (Test-Path -LiteralPath $ready) { Remove-Item -LiteralPath $ready }
    $desktop = [Diagnostics.Process]::Start((New-LiteListTestProcess 'LiteList.exe' @(
        '--test-window', '--cli-access', 'write', '--mcp-access', 'read'
    )))
    try {
        $timer = [Diagnostics.Stopwatch]::StartNew()
        while (!(Test-Path -LiteralPath $ready)) {
            if ($desktop.HasExited -or $timer.Elapsed.TotalSeconds -gt 12) { throw 'Isolated desktop failed to start.' }
            Start-Sleep -Milliseconds 50
        }
        $cli = Invoke-LiteListTestProcess 'LiteList-CLI.exe' @('--json','--version')
        if ($cli.data.version -ne $version) { throw 'CLI reported unexpected version.' }
        $saved = Invoke-LiteListTestProcess 'LiteList-CLI.exe' @(
            '--json','task','add',$taskText,'--request-id','smoke-001'
        )
        if (!$saved.success -or $saved.state -ne 'saved' -or $saved.replayed -ne $Restarted -or
            $saved.data.ids.Count -ne 1 -or $saved.data.ids[0] -ne '1') { throw 'CLI receipt or replay failed.' }
        Test-LiteListMcp -ReadOnly:$Restarted
    } finally {
        try {
            if (!$desktop.HasExited) {
                Invoke-LiteListTestProcess 'LiteList.exe' @('--quit')
                if (!$desktop.WaitForExit(10000)) { throw 'Isolated desktop failed to shut down.' }
            }
            if ($desktop.ExitCode -ne 0) { throw 'Isolated desktop exited with an error.' }
        } finally {
            if (!$desktop.HasExited) { $desktop.Kill(); $desktop.WaitForExit() }
            $desktop.Dispose()
        }
    }
    $state = Get-Content -LiteralPath $main -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($state.version -ne $schema -or $state.tasks.Count -ne 1 -or $state.tasks[0].text -cne $taskText -or
        $state.notes[0].body -ne 'preserve-note' -or $state.settings.draft -ne 'preserve-draft' -or
        $state.agent_receipts.Count -ne 1 -or $state.agent_receipts[0].request_id -ne 'smoke-001') {
        throw 'Migration or restart changed the stored data.'
    }
    if ((Get-FileHash -LiteralPath (Join-Path $data "state.pre-v$schema.json") -Algorithm SHA256).Hash -ne $legacyHash) {
        throw 'Migration did not preserve the original bytes.'
    }
}

$tempRoot = [IO.Path]::GetFullPath([IO.Path]::GetTempPath())
$name = 'LiteList smoke ' + [guid]::NewGuid().ToString('N')
$root = Join-Path $tempRoot $name
$bin = Join-Path $root 'bin'
$data = Join-Path $root '测试清单'
$taskText = '验收 Windows package 📝'
$main = Join-Path $data 'state.json'
New-Item -ItemType Directory -Path $root | Out-Null
try {
    [IO.Compression.ZipFile]::ExtractToDirectory($archiveFile.FullName, $bin)
    $docs = @('README.md','LICENSE','notices/COPYRIGHT-library.html')
    if ([version]$version -ge [version]'0.7.0') {
        $docs += 'docs/API.md','examples/automation.py','examples/events.ps1'
    }
    if ([version]$version -ge [version]'1.0.0') { $docs += 'docs/RELEASE.md' }
    foreach ($file in $docs) {
        if (!(Get-Item -LiteralPath (Join-Path $bin $file)).Length) { throw "Empty $file" }
    }
    $readme = Get-Content -Raw -Encoding UTF8 -LiteralPath (Join-Path $bin 'README.md')
    # Older release archives predate the split guides. Check the links actually shipped.
    foreach ($link in [regex]::Matches($readme, '(?:\]\(|src=")((?:docs|examples)/[\w.-]+)')) {
        $path = Join-Path $bin $link.Groups[1].Value
        if (!(Get-Item -LiteralPath $path).Length) { throw "Missing or empty README asset $path" }
    }
    if (!$readme.Contains($version) -or !$readme.Contains('LiteList-MCP.exe') -or !$readme.Contains('LiteList-CLI.exe')) {
        throw 'Packaged README does not match this version.'
    }
    $signer = $SignThumbprint
    foreach ($file in 'LiteList.exe','LiteList-CLI.exe','LiteList-MCP.exe') {
        $exe = Get-Item -LiteralPath (Join-Path $bin $file)
        if ($exe.VersionInfo.ProductVersion -ne $version) { throw "Wrong version on $file" }
        $reader = [IO.BinaryReader]::new($exe.OpenRead())
        try {
            $reader.BaseStream.Position = 0x3C
            $reader.BaseStream.Position = $reader.ReadUInt32()
            if ($reader.ReadUInt32() -ne 0x4550 -or $reader.ReadUInt16() -ne 0x8664) { throw "Expected x64 PE for $file" }
        } finally { $reader.Dispose() }
        if ($RequireSignature -or $signer) {
            $signature = Get-AuthenticodeSignature -LiteralPath $exe.FullName
            if ($signature.Status -ne 'Valid' -or $signature.SignatureType -ne 'Authenticode' -or
                !$signature.TimeStamperCertificate -or ($signer -and $signature.SignerCertificate.Thumbprint -ne $signer)) {
                throw "Missing or invalid signed release for $file"
            }
            $signer = $signature.SignerCertificate.Thumbprint
        }
    }
    New-Item -ItemType Directory -Path $data | Out-Null
    '{"version":2,"next_id":1,"tasks":[],"settings":{"collapsed":true,"topmost":false,"draft":"preserve-draft"},"notes":[{"id":1,"visible":false,"body":"preserve-note"}]}' |
        Set-Content -LiteralPath $main -Encoding utf8NoBOM
    $legacyHash = (Get-FileHash -LiteralPath $main -Algorithm SHA256).Hash
    Test-LiteListSession $false
    Test-LiteListSession $true
    Write-Output "LiteList $version passed ZIP, version, README, migration (v2 to v$schema), CLI, MCP (27/9), restart and idempotence checks."
    if ($signer) { Write-Output "Verified Authenticode signatures and timestamps for signer $signer" }
    else { Write-Output 'Signature verification skipped.' }
} finally {
    $actual = (Resolve-Path -LiteralPath $root).ProviderPath
    if ($actual -ne [IO.Path]::Combine($tempRoot, $name) -or
        (Get-Item -LiteralPath $actual).Attributes.HasFlag([IO.FileAttributes]::ReparsePoint)) {
        throw 'Unexpected temporary directory. Refusing cleanup.'
    }
    Remove-Item -LiteralPath $actual -Recurse -Force
}
