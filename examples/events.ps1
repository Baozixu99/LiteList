#Requires -Version 7.0
# Read metadata only. Retain the id after successfully processing each frame.
[CmdletBinding()]
param(
    [ValidateRange(1,65535)][int]$Port = 17381,
    [string]$LastEventId,
    [switch]$Once
)
$ErrorActionPreference = 'Stop'
if (!$env:LITELIST_HTTP_TOKEN) { throw '请先设置 LITELIST_HTTP_TOKEN' }
$handler = [Net.Http.HttpClientHandler]::new()
$handler.AllowAutoRedirect = $false
$handler.UseProxy = $false
$client = [Net.Http.HttpClient]::new($handler)
$client.DefaultRequestHeaders.Authorization = [Net.Http.Headers.AuthenticationHeaderValue]::new('Bearer', $env:LITELIST_HTTP_TOKEN)
if ($LastEventId) {
    $client.DefaultRequestHeaders.Add('Last-Event-ID', $LastEventId)
}
try {
    $uri = "http://127.0.0.1:$Port/api/v1/events"
    $response = $client.GetAsync($uri, [Net.Http.HttpCompletionOption]::ResponseHeadersRead).GetAwaiter().GetResult()
    $null = $response.EnsureSuccessStatusCode()
    $reader = [IO.StreamReader]::new($response.Content.ReadAsStream(), [Text.Encoding]::UTF8)
    try {
        $id = $kind = $data = $null
        while ($null -ne ($line = $reader.ReadLine())) {
            if ($line.StartsWith('id: ')) { $id = $line.Substring(4) }
            elseif ($line.StartsWith('event: ')) { $kind = $line.Substring(7) }
            elseif ($line.StartsWith('data: ')) { $data = $line.Substring(6) }
            elseif (!$line -and $id -and $kind -and $data) {
                [pscustomobject]@{ Id = $id; Event = $kind; Data = ($data | ConvertFrom-Json) }
                if ($Once) { break }
                $id = $kind = $data = $null
            }
        }
    } finally {
        $reader.Dispose()
        $response.Dispose()
    }
} finally {
    $client.Dispose()
}
