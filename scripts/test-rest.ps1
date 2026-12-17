#requires -Version 7.4
[CmdletBinding()]
param([Parameter(Mandatory)][string]$BinFolder)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$desktop = (Get-Item -LiteralPath (Join-Path $BinFolder 'LiteList.exe')).FullName
$temp = (Get-Item -LiteralPath ([IO.Path]::GetTempPath())).FullName
$leaf = 'LiteList-REST-smoke-' + [guid]::NewGuid().ToString('N')
$isolated = (New-Item -Path (Join-Path $temp $leaf) -ItemType Directory).FullName
$bearer = [Convert]::ToHexString([Security.Cryptography.RandomNumberGenerator]::GetBytes(32))
$claim = [Convert]::ToHexString([Security.Cryptography.RandomNumberGenerator]::GetBytes(32))
$seen = [Collections.Generic.HashSet[string]]::new()
$startArgs = @('--data-dir', ('"' + $isolated + '"'))
$flags = @('--test-window', '--http-port', '0', '--http-access', 'write', '--http-allow-delete',
    '--http-notes', 'write', '--http-workflow', 'write', '--http-reminders', 'write', '--http-events')
$app = $null

function Assert-LiteListSmoke([bool]$Valid, [string]$Message) {
    if (!$Valid) { throw "REST smoke test failed. $Message" }
}
function Invoke-LiteListSmoke([string]$Operation, [string]$Method, [string]$Path,
    [hashtable]$Payload, [int]$ExpectedStatus = 200, [string]$ErrorCode = '', [switch]$NoAuth) {
    $argsHttp = @{
        Method = $Method
        Uri = "$baseUri/$Path"
        NoProxy = $true
        SkipHttpErrorCheck = $true
        StatusCodeVariable = 'receivedStatus'
        MaximumRedirection = 0
        TimeoutSec = 12
    }
    if (!$NoAuth) { $argsHttp.Headers = @{Authorization = "Bearer $bearer"} }
    if ($null -ne $Payload) {
        if (!$Payload.ContainsKey('request_id')) { $Payload.request_id = [guid]::NewGuid().ToString('N') }
        $argsHttp.ContentType = 'application/json; charset=utf-8'
        $argsHttp.Body = [Text.Encoding]::UTF8.GetBytes(($Payload | ConvertTo-Json -Depth 8 -Compress))
    }
    $reply = Invoke-RestMethod @argsHttp
    $wire = $reply | ConvertTo-Json -Depth 20 -Compress
    Assert-LiteListSmoke (!$wire.Contains($bearer) -and !$wire.Contains($claim) -and !$wire.Contains('token_hash')) "Unexpected credential data on $Operation"
    Assert-LiteListSmoke ($receivedStatus -eq $ExpectedStatus) "$Operation returned HTTP $receivedStatus, expected $ExpectedStatus. $wire"
    if ($ExpectedStatus -ne 200) {
        Assert-LiteListSmoke (!$reply.success -and $reply.error.code -eq $ErrorCode) "Unexpected error on $Operation. $wire"
        return
    }
    Assert-LiteListSmoke ($reply.success -eq $true) "$Operation did not succeed"
    if ($null -ne $Payload) {
        Assert-LiteListSmoke ($reply.state -eq 'saved' -and $reply.request_id -eq $Payload.request_id) "Missing save acknowledgement for $Operation"
    }
    $null = $seen.Add($Operation)
    return $reply
}
function Get-LiteListSmokeTask {
    return (Invoke-LiteListSmoke 'get_task' GET "tasks/$taskId").data.task
}
function Read-LiteListSmokeEvent([string]$Cursor = '') {
    $handler = [Net.Http.HttpClientHandler]::new()
    $handler.UseProxy = $false
    $handler.AllowAutoRedirect = $false
    $http = [Net.Http.HttpClient]::new($handler)
    $http.Timeout = [TimeSpan]::FromSeconds(5)
    $http.DefaultRequestHeaders.Authorization = [Net.Http.Headers.AuthenticationHeaderValue]::new('Bearer', $bearer)
    if ($Cursor) { $http.DefaultRequestHeaders.Add('Last-Event-ID', $Cursor) }
    $response = $null
    $reader = $null
    try {
        $response = $http.GetAsync("$baseUri/events",[Net.Http.HttpCompletionOption]::ResponseHeadersRead).GetAwaiter().GetResult()
        Assert-LiteListSmoke ($response.IsSuccessStatusCode -and $response.Content.Headers.ContentType.MediaType -eq 'text/event-stream') 'SSE connection'
        $reader = [IO.StreamReader]::new($response.Content.ReadAsStream(), [Text.Encoding]::UTF8)
        $entry = @{}
        for ($index = 0; $index -lt 8; $index++) {
            $line = $reader.ReadLineAsync().WaitAsync([TimeSpan]::FromSeconds(4)).GetAwaiter().GetResult()
            if ([string]::IsNullOrEmpty($line)) { break }
            if ($line -match '^(id|event|data): *(.*)$') { $entry[$Matches[1]] = $Matches[2] }
        }
        Assert-LiteListSmoke ($entry.ContainsKey('id') -and $entry.ContainsKey('event') -and $entry.ContainsKey('data')) 'Incomplete SSE event'
        return $entry
    } finally {
        if ($null -ne $reader) { $reader.Dispose() }
        if ($null -ne $response) { $response.Dispose() }
        $http.Dispose()
    }
}

try {
    $app = Start-Process -FilePath $desktop -ArgumentList ($startArgs + $flags) -WindowStyle Hidden -PassThru -Environment @{LITELIST_HTTP_TOKEN=$bearer}
    $diagnostics = Join-Path $isolated 'startup-diagnostics.txt'
    $deadline = (Get-Date).AddSeconds(10)
    $port = 0
    do {
        if ($app.HasExited) { throw 'Test process exited before reporting its port' }
        if ((Test-Path -LiteralPath $diagnostics) -and (Get-Content -LiteralPath $diagnostics -Raw -Encoding utf8) -match '\bhttp_port=(\d+)') {
            $port = [int]$Matches[1]
            break
        }
        Start-Sleep -Milliseconds 80
    } until ((Get-Date) -ge $deadline)
    Assert-LiteListSmoke ($port -gt 0) 'No test port found'
    $baseUri = "http://127.0.0.1:$port/api/v1"
    Write-Output ("Testing LiteList {0} with an isolated profile on port {1}" -f (Get-Item -LiteralPath $desktop).VersionInfo.ProductVersion,$port)
    Invoke-LiteListSmoke 'missing token' GET tasks -ExpectedStatus 401 -ErrorCode unauthorized -NoAuth
    Invoke-LiteListSmoke 'invalid query' GET 'tasks?foo=unknown' -ExpectedStatus 400 -ErrorCode invalid_arguments
    $ready = Read-LiteListSmokeEvent
    Assert-LiteListSmoke ($ready.event -eq 'ready') 'Expected SSE ready event'

    $create = @{text='核对 ZIP + SHA'; tags=@('测试'); priority='high'; request_id='smoke-task-001'}
    $taskId = (Invoke-LiteListSmoke 'create_task' POST tasks $create).data.ids[0]
    $retry = Invoke-LiteListSmoke 'create_task' POST tasks $create
    Assert-LiteListSmoke ($retry.replayed -and $retry.data.ids[0] -eq $taskId) 'Repeated request created another task'
    $event = Read-LiteListSmokeEvent $ready.id
    $data = $event.data | ConvertFrom-Json
    Assert-LiteListSmoke ($event.event -eq 'change' -and $data.type -eq 'task_created' -and $data.id -eq $taskId -and !$event.data.Contains('ZIP')) 'SSE replay did not contain the first task change'
    $more = Invoke-LiteListSmoke 'create_tasks' POST 'tasks/batch' @{tasks=@(@{text='备用一'},@{text='备用二'})}
    Assert-LiteListSmoke ($more.data.ids.Count -eq 2) 'Batch size mismatch'
    $list = Invoke-LiteListSmoke 'list_tasks' GET 'tasks?status=pending&limit=2'
    Assert-LiteListSmoke ($list.data.tasks.Count -eq 2 -and $list.data.next_offset -eq 2) 'Broken pagination'
    $matchesPage = Invoke-LiteListSmoke 'search_tasks' GET 'tasks?query=ZIP+%2B+SHA&tag=%E6%B5%8B%E8%AF%95&priority=high'
    Assert-LiteListSmoke ($matchesPage.data.tasks.Count -eq 1 -and $matchesPage.data.tasks[0].id -eq $taskId) 'Search, tags or priority broken'
    $task = Get-LiteListSmokeTask
    Assert-LiteListSmoke ($task.source -eq 'http' -and $task.text -eq $create.text) 'Task text or provenance mismatch'
    $null = Invoke-LiteListSmoke 'update_task' PATCH "tasks/$taskId" @{text='核对完成 📝'; expected_revision=$task.revision}
    Invoke-LiteListSmoke 'stale revision' POST "tasks/$taskId/complete" @{expected_revision=$task.revision} 409 revision_conflict
    $null = Invoke-LiteListSmoke 'complete_task' POST "tasks/$taskId/complete" @{expected_revision=(Get-LiteListSmokeTask).revision}
    $task = Get-LiteListSmokeTask
    Assert-LiteListSmoke ($task.status -eq 'completed' -and $task.text -eq '核对完成 📝') 'Task update/completion mismatch'
    $null = Invoke-LiteListSmoke 'reopen_task' POST "tasks/$taskId/reopen" @{expected_revision=$task.revision}
    $null = Invoke-LiteListSmoke 'delete_task' DELETE "tasks/$taskId" @{expected_revision=(Get-LiteListSmokeTask).revision}
    Invoke-LiteListSmoke 'deleted task' GET "tasks/$taskId" -ExpectedStatus 404 -ErrorCode not_found
    $deleted = (Invoke-LiteListSmoke 'list_tasks' GET 'tasks?status=deleted').data.tasks[0]
    Assert-LiteListSmoke ($deleted.id -eq $taskId) 'Soft delete did not populate trash'
    $null = Invoke-LiteListSmoke 'restore_task' POST "tasks/$taskId/restore" @{expected_revision=$deleted.revision}
    Assert-LiteListSmoke ((Get-LiteListSmokeTask).status -eq 'pending') 'Failed to restore task'

    $noteId = (Invoke-LiteListSmoke 'create_note' POST notes @{title='测试'; body='草稿'}).data.ids[0]
    $notes = (Invoke-LiteListSmoke 'list_notes' GET notes).data.notes
    Assert-LiteListSmoke ($notes.Count -eq 1 -and $notes[0].id -eq $noteId) 'Note list mismatch'
    $null = Invoke-LiteListSmoke 'update_note' PATCH "notes/$noteId" @{title='测试笔记'; body='正文'; expected_revision=$notes[0].revision}
    $note = (Invoke-LiteListSmoke 'get_note' GET "notes/$noteId").data.note
    $null = Invoke-LiteListSmoke 'append_note' POST "notes/$noteId/append" @{text=' + ZIP'; expected_revision=$note.revision}
    $found = (Invoke-LiteListSmoke 'search_notes' GET 'notes?query=ZIP').data.notes
    Assert-LiteListSmoke ($found.Count -eq 1 -and $found[0].title -eq '测试笔记') 'Note search by appended text failed'
    $due = [DateTimeOffset]::UtcNow.AddDays(2).ToUnixTimeMilliseconds()
    $null = Invoke-LiteListSmoke 'set_reminder' PUT "tasks/$taskId/reminder" @{due_at=$due; expected_revision=(Get-LiteListSmokeTask).revision}
    $reminders = (Invoke-LiteListSmoke 'list_reminders' GET "reminders?before=$due").data.reminders
    Assert-LiteListSmoke ($reminders.Count -eq 1 -and $reminders[0].id -eq $taskId -and $reminders[0].due_at -eq $due) 'Reminder set/list mismatch'
    $null = Invoke-LiteListSmoke 'cancel_reminder' DELETE "tasks/$taskId/reminder" @{expected_revision=$reminders[0].revision}
    Assert-LiteListSmoke ((Invoke-LiteListSmoke 'list_reminders' GET reminders).data.reminders.Count -eq 0) 'Reminder not canceled'
    Assert-LiteListSmoke ((Invoke-LiteListSmoke 'get_today_summary' GET today).data.pending -eq 3) 'Today count mismatch'

    $steps = @(
        @('claim_task', 'claim', @{assignee='QA'; lease_seconds=900}, 'in_progress'),
        @('release_task', 'release', @{}, 'available'),
        @('claim_task', 'claim', @{assignee='QA'; lease_seconds=600}, 'in_progress'),
        @('update_progress', 'progress', @{progress=72; message='checking'}, 'in_progress'),
        @('report_blocker', 'blocker', @{message='等待校验'}, 'blocked'),
        @('submit_result', 'submit', @{result='校验通过'}, 'submitted'),
        @('request_review', 'review', @{}, 'review')
    )
    $task = Get-LiteListSmokeTask
    foreach ($step in $steps) {
        if ($step[0] -eq 'claim_task') { $claim = [Convert]::ToHexString([Security.Cryptography.RandomNumberGenerator]::GetBytes(32)) }
        $payload = $step[2] + @{claim_token=$claim; expected_revision=$task.revision}
        $null = Invoke-LiteListSmoke $step[0] POST "tasks/$taskId/$($step[1])" $payload
        $task = Get-LiteListSmokeTask
        Assert-LiteListSmoke ($task.workflow.status -eq $step[3] -and $task.status -eq 'pending') "Invalid state after $($step[0])"
    }
    $review = (Invoke-LiteListSmoke 'list_agent_tasks' GET 'agent/tasks?status=review&assignee=QA').data.tasks
    Assert-LiteListSmoke ($review.Count -eq 1 -and $review[0].workflow.result -eq '校验通过') 'Missing review'
    Invoke-LiteListSmoke 'review guard' POST "tasks/$taskId/complete" @{expected_revision=$task.revision} 409 workflow_locked
    $reset = Read-LiteListSmokeEvent 'unrecognized-999'
    Assert-LiteListSmoke ($reset.event -eq 'reset') 'Expected SSE reset for unknown cursor'
    $raw = Get-Content -LiteralPath (Join-Path $isolated 'state.json') -Raw -Encoding utf8
    Assert-LiteListSmoke (!$raw.Contains($bearer) -and !$raw.Contains($claim)) 'Token stored in clear text'
    $saved = $raw | ConvertFrom-Json -Depth 25
    Assert-LiteListSmoke ($saved.agent_receipts.Count -eq 19 -and @($saved.agent_receipts | Where-Object client -ne 'http').Count -eq 0) 'Expected 19 distinct HTTP writes on disk'
    Assert-LiteListSmoke ($seen.Count -eq 27) "Expected 27 distinct operations, got $($seen.Count)"
} finally {
    $exited = $false
    if ($null -ne $app -and !$app.HasExited) {
        $null = Start-Process -FilePath $desktop -ArgumentList ($startArgs + @('--quit')) -WindowStyle Hidden -Wait
        $exited = $app.WaitForExit(10000)
        if (!$exited) {
            $app.Kill()
            $app.WaitForExit()
        }
    }
    if (Test-Path -LiteralPath $isolated -PathType Container) {
        $target = Get-Item -LiteralPath $isolated
        if ($target.FullName -ne (Join-Path $temp $leaf) -or $target.Name -ne $leaf -or $target.LinkType) {
            throw 'Temporary path mismatch. Refusing cleanup.'
        }
        Remove-Item -LiteralPath $target.FullName -Recurse -Force
    }
}
Assert-LiteListSmoke ($exited -and $app.ExitCode -eq 0) 'Isolated desktop did not exit normally'
Write-Output 'PASS: 27/27 REST operations, 19 persisted writes, SSE ready/replay/reset, auth, conflict, idempotency and review protection.'
