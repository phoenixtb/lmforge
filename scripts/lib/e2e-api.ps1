# Shared LMForge live-API helpers for E2E scripts (Windows) — dot-source only.
if ($script:LMForgeE2eApiLoaded) { return }
$script:LMForgeE2eApiLoaded = $true

$E2eLibDir = Split-Path -Parent $MyInvocation.MyCommand.Path
. (Join-Path $E2eLibDir "e2e-defaults.ps1")

function Initialize-E2eModels {
    if (-not $env:CHAT_MODEL)   { $script:ChatModel   = $E2E_CHAT_MODEL }   else { $script:ChatModel   = $env:CHAT_MODEL }
    if (-not $env:EMBED_MODEL)  { $script:EmbedModel  = $E2E_EMBED_MODEL }  else { $script:EmbedModel  = $env:EMBED_MODEL }
    if (-not $env:VLM_MODEL)    { $script:VlmModel    = $E2E_VLM_MODEL }    else { $script:VlmModel    = $env:VLM_MODEL }
    if (-not $env:RERANK_MODEL) { $script:RerankModel = $E2E_RERANK_MODEL } else { $script:RerankModel = $env:RERANK_MODEL }
    if (-not $env:MTP_MODEL)    { $script:MtpModel    = $E2E_MTP_MODEL }    else { $script:MtpModel    = $env:MTP_MODEL }
    if (-not $env:LF_HOST)      { $script:LfHost      = "http://127.0.0.1:11430" } else { $script:LfHost = $env:LF_HOST }
}
Initialize-E2eModels

function Test-E2eHealth {
    param([string]$HostUrl = $script:LfHost)
    try {
        Invoke-WebRequest -Uri "$HostUrl/health" -UseBasicParsing -TimeoutSec 3 | Out-Null
        return $true
    } catch { return $false }
}

function Wait-E2eHealth {
    param([int]$TimeoutSec = 90, [string]$HostUrl = $script:LfHost)
    for ($i = 1; $i -le $TimeoutSec; $i++) {
        if (Test-E2eHealth -HostUrl $HostUrl) { return $true }
        Start-Sleep -Seconds 1
    }
    return $false
}

# Poll until a resident slot reports status=ready (handles post-burst warm-up).
function Wait-E2eSlotReady {
    param([string]$ModelId, [int]$TimeoutSec = 90, [string]$HostUrl = $script:LfHost)
    for ($i = 1; $i -le $TimeoutSec; $i++) {
        try {
            $slot = (Invoke-RestMethod -Uri "$HostUrl/lf/status" -TimeoutSec 10).running_models |
                Where-Object { $_.model_id -eq $ModelId } | Select-Object -First 1
            if (-not $slot) { return $false }
            if ($slot.status -eq "ready") { return $true }
        } catch {}
        Start-Sleep -Seconds 1
    }
    return $false
}

function Resolve-E2eBin {
    param([string]$RepoRoot)
    $candidates = @(
        $env:LF_BIN,
        (Join-Path $RepoRoot "target\debug\lmforge.exe"),
        (Join-Path $RepoRoot "target\release\lmforge.exe"),
        "$env:USERPROFILE\.lmforge\bin\lmforge.exe",
        "$env:LOCALAPPDATA\lmforge\bin\lmforge.exe"
    ) | Where-Object { $_ }
    foreach ($c in $candidates) {
        if (Test-Path $c) { return (Resolve-Path $c).Path }
    }
    $cmd = Get-Command lmforge -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    return $null
}

# `lmforge pull` prints a native indicatif progress bar to STDERR and status
# lines ("already installed", …) to STDOUT. Redirect only STDOUT to a temp file
# (for the "already installed" probe); leave STDERR attached to the console with
# -NoNewWindow so the real bar renders live instead of being swallowed.
function Pull-E2eModelIfNeeded {
    param([string]$Bin, [string]$Model, [ref]$PulledFlag, [int]$Retries = 3)
    # Retry transient HF download failures (connection reset, body decode errors)
    # with backoff so a flaky network doesn't fail the whole gate. A non-network
    # failure (e.g. bad model id) still surfaces after the attempts are exhausted.
    $attempt = 0
    while ($true) {
        $attempt++
        $outFile = New-TemporaryFile
        try {
            $p = Start-Process -FilePath $Bin -ArgumentList @("pull", $Model) -NoNewWindow -PassThru `
                -RedirectStandardOutput $outFile.FullName
            # Cache the OS handle BEFORE waiting; without this the .NET Process object
            # releases the handle on exit and $p.ExitCode reads back $null, so a
            # successful pull (exit 0) is misreported as a failure.
            $null = $p.Handle
            $p.WaitForExit()
            $out = (Get-Content $outFile.FullName -Raw -EA SilentlyContinue)
            if ($p.ExitCode -eq 0) {
                if ($out -match 'already installed') { return "already present" }
                $PulledFlag.Value = $true
                return "downloaded"
            }
            if ($attempt -le $Retries) {
                $wait = [Math]::Min(30, [Math]::Pow(2, $attempt))
                Write-Host "  [!] pull $Model failed (exit $($p.ExitCode)), retry $attempt/$Retries in ${wait}s..." -ForegroundColor Yellow
                Start-Sleep -Seconds $wait
                continue
            }
            throw "pull $Model failed (exit $($p.ExitCode)) after $Retries retries: $out"
        } finally {
            Remove-Item $outFile.FullName -EA SilentlyContinue
        }
    }
}

function Get-E2eStatus {
    param([string]$HostUrl = $script:LfHost)
    Invoke-RestMethod -Uri "$HostUrl/lf/status" -TimeoutSec 15
}

function Test-E2eEngineSupportsRerank {
    param([string]$HostUrl = $script:LfHost)
    $eng = (Invoke-RestMethod "$HostUrl/lf/engines").engines | Where-Object { $_.active } | Select-Object -First 1
    return ($eng.supports_reranking -eq $true)
}

function Test-E2eModelInstalled {
    param([string]$Model, [string]$HostUrl = $script:LfHost)
    try {
        $m = (Invoke-RestMethod "$HostUrl/lf/model/list" -TimeoutSec 10).models |
            Where-Object { $_.id -eq $Model } | Select-Object -First 1
        return [bool]$m
    } catch { return $false }
}

function Test-E2eModelThinkingCapable {
    param([string]$Model = $script:ChatModel, [string]$HostUrl = $script:LfHost)
    try {
        $m = (Invoke-RestMethod "$HostUrl/lf/model/list").models | Where-Object { $_.id -eq $Model } | Select-Object -First 1
        return ($m.capabilities.thinking -eq $true)
    } catch { return $false }
}

# think=true (top-level), non-streaming → expect reasoning_content + answer.
function Invoke-E2eChatThinkOn {
    param([string]$Text, [string]$Model = $script:ChatModel, [int]$MaxTokens = 512, [string]$HostUrl = $script:LfHost)
    $body = @{
        model = $Model
        messages = @(@{ role = "user"; content = $Text })
        stream = $false; max_tokens = $MaxTokens; temperature = 0.6; think = $true
    }
    Invoke-RestMethod -Uri "$HostUrl/v1/chat/completions" -Method Post `
        -Body ($body | ConvertTo-Json -Depth 8 -Compress) -ContentType "application/json" -TimeoutSec 180
}

# think=true + thinking_budget → orchestrator → expect answer.
function Invoke-E2eChatThinkBudget {
    param([string]$Text, [string]$Model = $script:ChatModel, [int]$MaxTokens = 512, [int]$Budget = 256, [string]$HostUrl = $script:LfHost)
    $body = @{
        model = $Model
        messages = @(@{ role = "user"; content = $Text })
        stream = $false; max_tokens = $MaxTokens; temperature = 0.6; think = $true; thinking_budget = $Budget
    }
    Invoke-RestMethod -Uri "$HostUrl/v1/chat/completions" -Method Post `
        -Body ($body | ConvertTo-Json -Depth 8 -Compress) -ContentType "application/json" -TimeoutSec 180
}

function Invoke-E2eEmbed {
    param([string]$Text, [string]$Model = $script:EmbedModel, [string]$HostUrl = $script:LfHost)
    $body = @{ model = $Model; input = $Text } | ConvertTo-Json -Compress
    Invoke-RestMethod -Uri "$HostUrl/v1/embeddings" -Method Post -Body $body -ContentType "application/json" -TimeoutSec 180
}

function Invoke-E2eChat {
    param(
        [string]$Text,
        [string]$Model = $script:ChatModel,
        [int]$MaxTokens = $E2E_CHAT_MAX_TOKENS,
        [string]$HostUrl = $script:LfHost,
        [switch]$DisableThinking
    )
    $body = @{
        model = $Model
        messages = @(@{ role = "user"; content = $Text })
        stream = $false
        max_tokens = $MaxTokens
        temperature = 0
    }
    if ($DisableThinking -or $Model -match 'qwen3') {
        $body.chat_template_kwargs = @{ enable_thinking = $false }
    }
    Invoke-RestMethod -Uri "$HostUrl/v1/chat/completions" -Method Post `
        -Body ($body | ConvertTo-Json -Depth 8 -Compress) -ContentType "application/json" -TimeoutSec 180
}

# ── Batch 2 §2.2: tool calling / response_format ─────────────────────────────

# Single-function `tools` fixture for the round-trip probe (TC-E16) — mirrors
# `e2e_tools_weather_json` in the bash lib.
function Get-E2eToolsWeather {
    @(@{
        type     = "function"
        function = @{
            name        = "get_weather"
            description = "Get the current weather for a city"
            parameters  = @{
                type       = "object"
                properties = @{ location = @{ type = "string"; description = "City name, e.g. Paris" } }
                required   = @("location")
            }
        }
    })
}

# `tool_choice` forces the call deterministically rather than hoping the
# prompt "strongly triggers" it — see the bash lib's `e2e_api_chat_tools`
# comment for the rationale. qwen3.5 models get `enable_thinking:false` so a
# `<think>` block can't precede/replace the tool call.
function Invoke-E2eChatTools {
    param(
        [string]$Text = "What is the weather in Paris? Use the get_weather tool.",
        [string]$Model = $script:ChatModel,
        [int]$MaxTokens = 128,
        [string]$HostUrl = $script:LfHost
    )
    $body = @{
        model       = $Model
        messages    = @(@{ role = "user"; content = $Text })
        stream      = $false
        max_tokens  = $MaxTokens
        temperature = 0
        tools       = @(Get-E2eToolsWeather)   # @(): a one-element function result unrolls to an object
        tool_choice = @{ type = "function"; function = @{ name = "get_weather" } }
    }
    if ($Model -match 'qwen3') { $body.chat_template_kwargs = @{ enable_thinking = $false } }
    Invoke-RestMethod -Uri "$HostUrl/v1/chat/completions" -Method Post `
        -Body ($body | ConvertTo-Json -Depth 10 -Compress) -ContentType "application/json" -TimeoutSec 180
}

# Streaming variant. `Invoke-WebRequest` doesn't expose incremental SSE
# delivery in a way that's worth the complexity here — the test only needs
# the *complete* accumulated stream text (same as the bash lib's `curl -sN`
# capture), so we just wait for the response to finish and read `.Content`.
function Invoke-E2eChatToolsStream {
    param(
        [string]$Text = "What is the weather in Paris? Use the get_weather tool.",
        [string]$Model = $script:ChatModel,
        [int]$MaxTokens = 128,
        [string]$HostUrl = $script:LfHost
    )
    $body = @{
        model       = $Model
        messages    = @(@{ role = "user"; content = $Text })
        stream      = $true
        max_tokens  = $MaxTokens
        temperature = 0
        tools       = @(Get-E2eToolsWeather)   # @(): a one-element function result unrolls to an object
        tool_choice = @{ type = "function"; function = @{ name = "get_weather" } }
    }
    if ($Model -match 'qwen3') { $body.chat_template_kwargs = @{ enable_thinking = $false } }
    $resp = Invoke-WebRequest -Uri "$HostUrl/v1/chat/completions" -Method Post -UseBasicParsing `
        -Body ($body | ConvertTo-Json -Depth 10 -Compress) -ContentType "application/json" -TimeoutSec 180
    return [string]$resp.Content
}

# Accumulate `delta.tool_calls[0]` across the raw SSE text — mirrors
# `e2e_extract_streamed_tool_call` in the bash lib (name once, arguments
# concatenated). Single-tool-call scope only (index 0). Returns a
# [pscustomobject] with Name/Arguments so the caller doesn't need PowerShell's
# awkward multi-value-return idioms.
function Get-E2eStreamedToolCall {
    param([string]$Sse)
    $name = ""
    $argsAccum = ""
    foreach ($line in ($Sse -split "`n")) {
        $line = $line.TrimEnd("`r")
        if (-not $line.StartsWith("data: ")) { continue }
        $payload = $line.Substring(6)
        if (-not $payload -or $payload -eq "[DONE]") { continue }
        try {
            $obj = $payload | ConvertFrom-Json -ErrorAction Stop
            $tc = $obj.choices[0].delta.tool_calls[0]
            if ($tc -and $tc.function.name) { $name = [string]$tc.function.name }
            if ($tc -and $tc.function.arguments) { $argsAccum += [string]$tc.function.arguments }
        } catch { continue }
    }
    [pscustomobject]@{ Name = $name; Arguments = $argsAccum }
}

function Assert-E2eToolCall {
    param($Resp, [string]$Label = "tools", [string]$ExpectedName = "get_weather")
    $name = [string]$Resp.choices[0].message.tool_calls[0].function.name
    if ($name -ne $ExpectedName) {
        throw "${Label}: expected tool '$ExpectedName', got '$name'"
    }
    $toolArgs = [string]$Resp.choices[0].message.tool_calls[0].function.arguments
    try { $null = $toolArgs | ConvertFrom-Json -ErrorAction Stop } catch {
        throw "${Label}: tool arguments not valid JSON: $toolArgs"
    }
}

# `response_format: json_schema` round-trip probe (TC-E17). Mirrors
# `e2e_api_chat_json_schema` in the bash lib.
function Invoke-E2eChatJsonSchema {
    param(
        [string]$Text = "Generate a JSON object describing a fictional person, with their name and age.",
        [string]$Model = $script:ChatModel,
        [int]$MaxTokens = 128,
        [string]$HostUrl = $script:LfHost
    )
    $schema = @{
        type                 = "object"
        properties           = @{ name = @{ type = "string" }; age = @{ type = "integer" } }
        required             = @("name", "age")
        additionalProperties = $false
    }
    $body = @{
        model           = $Model
        messages        = @(@{ role = "user"; content = $Text })
        stream          = $false
        max_tokens      = $MaxTokens
        temperature     = 0
        response_format = @{ type = "json_schema"; json_schema = @{ name = "person"; strict = $true; schema = $schema } }
    }
    if ($Model -match 'qwen3') { $body.chat_template_kwargs = @{ enable_thinking = $false } }
    Invoke-RestMethod -Uri "$HostUrl/v1/chat/completions" -Method Post `
        -Body ($body | ConvertTo-Json -Depth 10 -Compress) -ContentType "application/json" -TimeoutSec 180
}

function Assert-E2eJsonSchema {
    param($Resp, [string]$Label = "json_schema")
    $content = [string]$Resp.choices[0].message.content
    if (-not $content.Trim()) { throw "${Label}: empty content" }
    try {
        $parsed = $content | ConvertFrom-Json -ErrorAction Stop
    } catch {
        throw "${Label}: content is not valid JSON — $($content.Substring(0, [Math]::Min(200, $content.Length)))"
    }
    $props = $parsed.PSObject.Properties.Name
    if (-not ($props -contains "name" -and $props -contains "age")) {
        throw "${Label}: content JSON missing required keys name/age"
    }
}

# ── Batch 3 §3.1: /v1/responses ──────────────────────────────────────────────

# `reasoning.effort = "none"` maps to think:false (mirrors the qwen3
# `enable_thinking:false` the chat helpers send) so reasoning can't eat the
# token budget before any answer text is produced. Mirrors the bash lib's
# `e2e_responses_payload`.
function Get-E2eResponsesBody {
    param([string]$Text, [string]$Model, [int]$MaxTokens, [bool]$Stream)
    @{
        model             = $Model
        input             = $Text
        stream            = $Stream
        max_output_tokens = $MaxTokens
        temperature       = 0
        reasoning         = @{ effort = "none" }
    } | ConvertTo-Json -Depth 6 -Compress
}

function Invoke-E2eResponses {
    param(
        [string]$Text = "Say hello in one short sentence.",
        [string]$Model = $script:ChatModel,
        [int]$MaxTokens = $E2E_CHAT_MAX_TOKENS,
        [string]$HostUrl = $script:LfHost
    )
    Invoke-RestMethod -Uri "$HostUrl/v1/responses" -Method Post `
        -Body (Get-E2eResponsesBody -Text $Text -Model $Model -MaxTokens $MaxTokens -Stream $false) `
        -ContentType "application/json" -TimeoutSec 180
}

# Streaming variant: returns the complete raw SSE text (same approach as
# `Invoke-E2eChatToolsStream`).
function Invoke-E2eResponsesStream {
    param(
        [string]$Text = "Say hello in one short sentence.",
        [string]$Model = $script:ChatModel,
        [int]$MaxTokens = $E2E_CHAT_MAX_TOKENS,
        [string]$HostUrl = $script:LfHost
    )
    $resp = Invoke-WebRequest -Uri "$HostUrl/v1/responses" -Method Post -UseBasicParsing `
        -Body (Get-E2eResponsesBody -Text $Text -Model $Model -MaxTokens $MaxTokens -Stream $true) `
        -ContentType "application/json" -TimeoutSec 180
    return [string]$resp.Content
}

# Concatenated message output_text parts of a non-stream Response object.
function Get-E2eResponsesText {
    param($Resp)
    $sb = ""
    foreach ($item in @($Resp.output)) {
        if ($item.type -eq "message") {
            foreach ($part in @($item.content)) {
                if ($part.type -eq "output_text") { $sb += [string]$part.text }
            }
        }
    }
    return $sb
}

function Assert-E2eResponses {
    param($Resp, [string]$Label = "responses")
    if ([string]$Resp.status -ne "completed") {
        throw "${Label}: status='$($Resp.status)' (want completed)"
    }
    if (-not (Get-E2eResponsesText -Resp $Resp).Trim()) { throw "${Label}: empty output_text" }
}

# Parse the raw SSE blob: returns Completed (response.completed event seen) and
# Text (concatenated response.output_text.delta payloads).
function Get-E2eResponsesStreamInfo {
    param([string]$Sse)
    $completed = $false
    $text = ""
    foreach ($line in ($Sse -split "`n")) {
        $line = $line.TrimEnd("`r")
        if ($line -eq "event: response.completed") { $completed = $true; continue }
        if (-not $line.StartsWith("data: ")) { continue }
        try {
            $obj = $line.Substring(6) | ConvertFrom-Json -ErrorAction Stop
            if ($obj.type -eq "response.output_text.delta") { $text += [string]$obj.delta }
        } catch { continue }
    }
    [pscustomobject]@{ Completed = $completed; Text = $text }
}

function Invoke-E2eVlmText {
    param(
        [string]$Model = $script:VlmModel,
        [string]$Text = $E2E_VLM_TEXT,
        [int]$MaxTokens = $E2E_VLM_TEXT_MAX_TOKENS,
        [string]$HostUrl = $script:LfHost
    )
    Invoke-E2eChat -Text $Text -Model $Model -MaxTokens $MaxTokens -HostUrl $HostUrl -DisableThinking
}

function Invoke-E2eVlmImageRemote {
    param(
        [string]$Model = $script:VlmModel,
        [string]$ImageUrl = $E2E_VLM_IMAGE_URL,
        [int]$MaxTokens = $E2E_VLM_IMAGE_MAX_TOKENS,
        [string]$HostUrl = $script:LfHost
    )
    $body = @{
        model = $Model
        messages = @(@{
            role = "user"
            content = @(
                @{ type = "text"; text = $E2E_VLM_REMOTE_PROMPT }
                @{ type = "image_url"; image_url = @{ url = $ImageUrl } }
            )
        })
        max_tokens = $MaxTokens
        temperature = 0
    }
    Invoke-RestMethod -Uri "$HostUrl/v1/chat/completions" -Method Post `
        -Body ($body | ConvertTo-Json -Depth 8 -Compress) -ContentType "application/json" -TimeoutSec 240
}

function Invoke-E2eVlmImageBase64 {
    param(
        [string]$Model = $script:VlmModel,
        [int]$MaxTokens = $E2E_VLM_IMAGE_MAX_TOKENS,
        [string]$HostUrl = $script:LfHost
    )
    $body = @{
        model = $Model
        messages = @(@{
            role = "user"
            content = @(
                @{ type = "text"; text = $E2E_VLM_BASE64_PROMPT }
                @{ type = "image_url"; image_url = @{ url = "data:image/png;base64,$E2E_RED_PNG_B64" } }
            )
        })
        max_tokens = $MaxTokens
        temperature = 0
    }
    Invoke-RestMethod -Uri "$HostUrl/v1/chat/completions" -Method Post `
        -Body ($body | ConvertTo-Json -Depth 8 -Compress) -ContentType "application/json" -TimeoutSec 180
}

function Invoke-E2eRerank {
    param([string]$Model = $script:RerankModel, [string]$HostUrl = $script:LfHost)
    $body = @{
        model = $Model
        query = $E2E_RERANK_QUERY
        documents = (Get-E2eRerankDocuments)
        top_n = 3
    } | ConvertTo-Json -Compress
    Invoke-RestMethod -Uri "$HostUrl/v1/rerank" -Method Post -Body $body -ContentType "application/json" -TimeoutSec 120
}

# POST /v1/rerank without throwing on 4xx/5xx: returns @{ Code; Body (parsed or $null); Raw }.
function Invoke-E2eRerankDocs {
    param([string]$Model, [string]$Query, [string[]]$Documents, [string]$HostUrl = $script:LfHost)
    $body = @{ model = $Model; query = $Query; documents = $Documents } | ConvertTo-Json -Depth 6 -Compress
    $code = 0; $raw = ""
    try {
        $resp = Invoke-WebRequest -Uri "$HostUrl/v1/rerank" -Method Post -Body $body `
            -ContentType "application/json" -UseBasicParsing -TimeoutSec 180 -ErrorAction Stop
        $code = [int]$resp.StatusCode; $raw = [string]$resp.Content
    } catch {
        if ($_.Exception.Response) { try { $code = [int]$_.Exception.Response.StatusCode } catch {} }
        if ($_.ErrorDetails -and $_.ErrorDetails.Message) { $raw = $_.ErrorDetails.Message } else { $raw = $_.Exception.Message }
    }
    $parsed = $null
    try { $parsed = $raw | ConvertFrom-Json } catch {}
    return @{ Code = $code; Body = $parsed; Raw = $raw }
}

# TC-E11 discrimination request: documents = [irrelevant, relevant].
function Invoke-E2eRerankPair {
    param([string]$Model = $script:RerankModel)
    Invoke-E2eRerankDocs -Model $Model -Query $E2E_RERANK_DISC_QUERY `
        -Documents @($E2E_RERANK_DISC_IRRELEVANT, $E2E_RERANK_DISC_RELEVANT)
}

# Returns $null when the pair discriminates (relevant index 1 is a probability
# > 0.5 beating index 0 by E2E_RERANK_MIN_MARGIN), else the failure reason.
function Test-E2eRerankDiscrimination {
    param($Result)
    $raw = [string]$Result.Raw
    if ($raw.Length -gt 300) { $raw = $raw.Substring(0, 300) }
    if ($Result.Code -ne 200 -or -not $Result.Body) { return "HTTP $($Result.Code) — $raw" }
    if ($Result.Body.score_type -ne "probability") { return "score_type is not 'probability' — $raw" }
    $rel = (@($Result.Body.results) | Where-Object { $_.index -eq 1 } | Select-Object -First 1).relevance_score
    $irr = (@($Result.Body.results) | Where-Object { $_.index -eq 0 } | Select-Object -First 1).relevance_score
    if ($null -eq $rel -or $null -eq $irr) { return "missing scores — $raw" }
    $rel = [double]$rel; $irr = [double]$irr
    if ($rel -lt 0 -or $rel -gt 1 -or $irr -lt 0 -or $irr -gt 1 -or $rel -le 0.5 -or ($rel - $irr) -lt $E2E_RERANK_MIN_MARGIN) {
        return "not discriminating — relevant=$rel irrelevant=$irr (need relevant>0.5, margin>=$E2E_RERANK_MIN_MARGIN)"
    }
    return $null
}

# Rerankers TC-E11 covers on the active engine (mirrors e2e_rerank_models_for_engine).
function Get-E2eRerankModelsForEngine {
    param([string]$Engine, [string]$RepoRoot)
    $fmt = switch ($Engine) { "omlx" { "mlx" } "llamacpp" { "gguf" } default { "" } }
    $extra = switch ($Engine) { "omlx" { $E2E_RERANK_EXTRA_OMLX } "llamacpp" { $E2E_RERANK_EXTRA_LLAMACPP } default { "" } }
    $catalog = if ($fmt) { Join-Path $RepoRoot "data\catalogs\$fmt.json" } else { "" }
    if ($env:E2E_RERANK_ALL -match '^(1|true|yes)$' -and $catalog -and (Test-Path $catalog)) {
        return @((Get-Content $catalog -Raw | ConvertFrom-Json).PSObject.Properties.Name |
            Where-Object { $_ -notlike "_*" -and $_ -match "rerank" })
    }
    return @(@($script:RerankModel) + @($extra -split '\s+' | Where-Object { $_ }) | Select-Object -Unique)
}

function Invoke-E2eMtpWarm {
    param(
        [string]$Model = $script:MtpModel,
        [int]$MaxTokens = $E2E_MTP_MAX_TOKENS,
        [string]$HostUrl = $script:LfHost
    )
    $env:LMFORGE_SPECULATIVE_MODE = "auto"
    $body = @{
        model = $Model
        messages = @(@{ role = "user"; content = $E2E_MTP_WARM })
        max_tokens = $MaxTokens
        temperature = 0
        think = $false
        chat_template_kwargs = @{ enable_thinking = $false }
    } | ConvertTo-Json -Depth 6 -Compress
    try {
        return Invoke-RestMethod -Uri "$HostUrl/v1/chat/completions" -Method Post -Body $body -ContentType "application/json" -TimeoutSec 240
    } finally {
        Remove-Item Env:LMFORGE_SPECULATIVE_MODE -ErrorAction SilentlyContinue
    }
}

function Assert-E2eEmbed($Resp, [string]$Label) {
    $dims = @($Resp.data[0].embedding).Count
    if ($dims -le 0) { throw "${Label}: empty embedding" }
}

# True for a long answer made of one or two characters (`GGGG...`), which a broken
# model gives with HTTP 200.
function Test-E2eGarbage([string]$Text) {
    $chars = ($Text -replace '\s', '').ToCharArray()
    return $chars.Count -ge 12 -and @($chars | Select-Object -Unique).Count -le 2
}

function Assert-E2eChat($Resp, [string]$Label, [int]$MinLen = 1) {
    $msg = $Resp.choices[0].message
    $txt = [string]$msg.content
    if ($msg.PSObject.Properties.Name -contains 'reasoning_content') {
        $txt += [string]$msg.reasoning_content
    }
    if (Test-E2eGarbage $txt) { throw "${Label}: garbage instead of an answer" }
    if (-not $txt -or $txt.Trim().Length -lt $MinLen) { throw "${Label}: empty or short content" }
}

function Get-E2eHttpPostCode {
    param([string]$Path, [string]$BodyJson, [string]$HostUrl = $script:LfHost)
    try {
        Invoke-WebRequest -Uri "$HostUrl$Path" -Method Post -Body $BodyJson -ContentType "application/json" -ErrorAction Stop | Out-Null
        return 200
    } catch {
        if ($_.Exception.Response) { return [int]$_.Exception.Response.StatusCode }
        return 0
    }
}

# ── Failure diagnostics ──────────────────────────────────────────────────────
# Capture HTTP status + error body for a failed request so a cold-load failure
# isn't an opaque exception message. Used only on the failure path.
function Get-E2ePostDiag {
    param([string]$Path, [string]$BodyJson, [string]$HostUrl = $script:LfHost)
    try {
        $resp = Invoke-WebRequest -Uri "$HostUrl$Path" -Method Post -Body $BodyJson `
            -ContentType "application/json" -UseBasicParsing -TimeoutSec 30 -ErrorAction Stop
        $b = [string]$resp.Content
        if ($b.Length -gt 300) { $b = $b.Substring(0, 300) }
        return "HTTP $([int]$resp.StatusCode) — $b"
    } catch {
        $code = 0
        if ($_.Exception.Response) { try { $code = [int]$_.Exception.Response.StatusCode } catch {} }
        $body = $null
        if ($_.ErrorDetails -and $_.ErrorDetails.Message) {
            $body = $_.ErrorDetails.Message              # PowerShell 7 puts the body here
        } elseif ($_.Exception.Response) {
            try {
                $sr = New-Object System.IO.StreamReader($_.Exception.Response.GetResponseStream())
                $body = $sr.ReadToEnd()
            } catch {}
        }
        if (-not $body) { $body = $_.Exception.Message }
        if ($body.Length -gt 300) { $body = $body.Substring(0, 300) }
        return "HTTP $code — $body"
    }
}

function Get-E2eEmbedDiag {
    param([string]$Model = $script:EmbedModel, [string]$Text = "probe")
    Get-E2ePostDiag "/v1/embeddings" (@{ model = $Model; input = $Text } | ConvertTo-Json -Compress)
}

function Get-E2eChatDiag {
    param([string]$Model = $script:ChatModel, [string]$Text = "probe")
    $b = @{ model = $Model; messages = @(@{ role = "user"; content = $Text }); stream = $false; max_tokens = 16 } |
        ConvertTo-Json -Depth 6 -Compress
    Get-E2ePostDiag "/v1/chat/completions" $b
}

function Get-E2eVlmRemoteDiag {
    param([string]$Model = $script:VlmModel, [string]$ImageUrl = $E2E_VLM_IMAGE_URL)
    $b = @{ model = $Model; max_tokens = 16; temperature = 0; messages = @(@{ role = "user"; content = @(
        @{ type = "text"; text = $E2E_VLM_REMOTE_PROMPT }
        @{ type = "image_url"; image_url = @{ url = $ImageUrl } }
    ) }) } | ConvertTo-Json -Depth 8 -Compress
    Get-E2ePostDiag "/v1/chat/completions" $b
}

function Get-E2eVlmBase64Diag {
    param([string]$Model = $script:VlmModel)
    $b = @{ model = $Model; max_tokens = 16; temperature = 0; messages = @(@{ role = "user"; content = @(
        @{ type = "text"; text = $E2E_VLM_BASE64_PROMPT }
        @{ type = "image_url"; image_url = @{ url = "data:image/png;base64,$E2E_RED_PNG_B64" } }
    ) }) } | ConvertTo-Json -Depth 8 -Compress
    Get-E2ePostDiag "/v1/chat/completions" $b
}

function Get-E2eRerankDiag {
    param([string]$Model = $script:RerankModel)
    $b = @{ model = $Model; query = $E2E_RERANK_QUERY; documents = (Get-E2eRerankDocuments); top_n = 3 } |
        ConvertTo-Json -Depth 6 -Compress
    Get-E2ePostDiag "/v1/rerank" $b
}

# "fail" for a 5xx (engine accepted the request and crashed — a real defect that
# must not hide as a missing capability); "skip" otherwise (4xx/000 = genuine
# capability gap). Input is a diag string "HTTP <code> — …".
function Get-E2eDiagClass {
    param([string]$Diag)
    if ($Diag -match 'HTTP\s+(5\d\d)\b') { return "fail" }
    return "skip"
}

function Remove-E2ePulledModels {
    param([string]$Bin, [hashtable]$PulledMap)
    $prevEap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        foreach ($kv in $PulledMap.GetEnumerator()) {
            if ($kv.Value) {
                Write-Host "  [*] removing $($kv.Key) (downloaded this run)" -ForegroundColor Cyan
                & $Bin models remove $kv.Key 2>&1 | Out-Null
            }
        }
    } finally {
        $ErrorActionPreference = $prevEap
    }
}
