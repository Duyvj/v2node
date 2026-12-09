# Writes rust/app/fixtures/panel/spec.jsonl: canned panel responses for rust/tools/paneldump.
# Run: powershell -NoProfile -File rust\tools\gen-panel-spec.ps1
$ErrorActionPreference = 'Stop'
$out = Join-Path $PSScriptRoot '..\app\fixtures\panel\spec.jsonl'
New-Item -ItemType Directory -Force (Split-Path $out) | Out-Null
$lines = New-Object System.Collections.Generic.List[string]

function J($o) { ConvertTo-Json -InputObject $o -Compress -Depth 30 }
function Node($extra) {
    $n = [ordered]@{ NodeID = 50; ApiKey = 'k'; RetryCount = 0; Timeout = 5 }
    if ($extra) { foreach ($k in $extra.Keys) { $n[$k] = $extra[$k] } }
    $n
}
function Case($name, $steps, $node) {
    if (-not $node) { $node = Node $null }
    $s = ($steps | ForEach-Object { J $_ }) -join ','
    $lines.Add('{"name":' + (J $name) + ',"node":' + (J $node) + ',"steps":[' + $s + ']}')
}
function Step($call, $body, $status, $headers) {
    $o = [ordered]@{ call = $call }
    if ($null -ne $body) { $o.body = $body }
    if ($status) { $o.status = $status }
    if ($headers) { $o.headers = $headers }
    $o
}
function HexStep($call, $hex, $headers) {
    $o = [ordered]@{ call = $call; body_hex = $hex }
    if ($headers) { $o.headers = $headers }
    $o
}

$base = '"base_config":{"push_interval":60,"pull_interval":"60"}'
$vless = '{"protocol":"vless","listen_ip":"0.0.0.0","server_port":443,"network":"tcp","network_settings":{ "a" : 1 },"tls":2,"tls_settings":{"server_names":["a.com","b.com"],"private_key":"pk","short_ids":["ab"],"dest":"a.com:443","xver":"1","reject_unknown_sni":"1","mldsa65Seed":"s"},"routes":[{"id":1,"match":["x","y"],"action":"block","action_value":null},{"id":2,"match":[],"action":"dns","action_value":"1.1.1.1"}],' + $base + ',"flow":"xtls-rprx-vision","encryption":"mlkem","encryption_settings":{"mode":"native","ticket":"t","server_padding":"p","private_key":"k"},"trusted_x_forwarded_for":["1.1.1.1"]}'

# ---- node config: state machine
Case 'n-etag-cycle' @(
    (Step node $vless 200 @{ ETag = '"e1"' }),
    (Step node '' 304),
    (Step node $vless 200 @{ ETag = '"e1"' }),
    (Step node '' 500),
    (Step node '' 500),
    (Step node $vless 200),
    (Step node $vless 200 @{ ETag = 'W/"e2"' })
)
Case 'n-html-500-then-ok' @((Step node '<html>500</html>' 500 @{ ETag = '"x"' }), (Step node '' 304), (Step node $vless 200))

# ---- node config: protocols
$i = 0
foreach ($p in 'vmess', 'trojan', 'hysteria2', 'tuic', 'anytls', 'shadowsocks', 'vless', '', 'http', 'VLESS') {
    $i++
    Case "n-proto-$i" @(, (Step node ('{"protocol":"' + $p + '","tls":1,"server_port":' + $i + ',' + $base + ',"cipher":"aes-128-gcm","server_key":"sk","congestion_control":"bbr","zero_rtt_handshake":true,"padding_scheme":["a=1"],"up_mbps":10,"down_mbps":20,"obfs":"salamander","obfs_password":"op","ignore_client_bandwidth":true}')))
}

# ---- node config: decode errors and quirks
$bodies = [ordered]@{
    'empty' = ''; 'space' = ' '; 'open' = '{'; 'unterminated' = '{"protocol":"vless"'; 'trailing' = '{"protocol":"vless"}x'
    'array' = '[]'; 'string' = '"x"'; 'null' = 'null'; 'emptyobj' = '{}'
    'casefold' = '{"Protocol":"VLESS","PROTOCOL":"trojan","Server_Port":443,' + $base + '}'
    'dup' = '{"protocol":"vless","protocol":"vmess",' + $base + '}'
    'unknown' = '{"protocol":"vless","zzz":[1,{"a":2}],' + $base + '}'
    'port-string' = '{"server_port":"443"}'; 'port-float' = '{"server_port":443.0}'; 'port-frac' = '{"server_port":443.5}'
    'port-exp' = '{"server_port":1e2}'; 'port-big' = '{"server_port":99999999999999999999}'; 'proto-num' = '{"protocol":1}'
    'tls-bool' = '{"tls":true}'; 'zrtt-num' = '{"zero_rtt_handshake":1}'; 'routes-obj' = '{"routes":{}}'
    'route-id-str' = '{"routes":[{"id":"1"}]}'; 'route-match-num' = '{"routes":[{"match":[1]}]}'
    'two-errors' = '{"server_port":"1","tls":"2"}'
    'xver-num' = '{"tls_settings":{"xver":1}}'; 'xver-empty' = '{"tls_settings":{"xver":""}}'; 'xver-abc' = '{"tls_settings":{"xver":"abc"}}'
    'xver-neg' = '{"tls_settings":{"xver":"-1"}}'; 'xver-space' = '{"tls_settings":{"xver":" 1"}}'
    'xver-null' = '{"protocol":"vless","tls_settings":{"xver":null},' + $base + '}'
    'xver-strnull' = '{"protocol":"vless","tls_settings":{"xver":"null"},' + $base + '}'
    'tls-port-num' = '{"tls_settings":{"server_port":443}}'
    'ns-null' = '{"protocol":"vless","network_settings":null,' + $base + '}'
    'ns-str' = '{"protocol":"vless","network_settings":"str",' + $base + '}'
    'ns-absent' = '{"protocol":"vless",' + $base + '}'
    'nulls' = '{"protocol":"vless","server_port":null,"routes":null,"tls_settings":null,"padding_scheme":null,' + $base + '}'
    'escapes' = '{"protocol":"vless","listen_ip":"😀\ud800x\n\t\"\\\/",' + $base + '}'
    'cert-default' = '{"protocol":"trojan","tls":1,"tls_settings":{"server_name":"t.com","cert_mode":"http"},' + $base + '}'
    'cert-dns' = '{"protocol":"trojan","tls":1,"tls_settings":{"server_name":"t.com","cert_mode":"dns","provider":"cloudflare","dns_env":"CF_API_TOKEN=a=b,CF_EMAIL=x@y,BAD,=v,K=","cert_file":"/c.pem","key_file":"/k.pem"},' + $base + '}'
    'cert-remote' = '{"protocol":"trojan","tls":1,"tls_settings":{"server_names":[],"server_name":"","cert_mode":"remote","tls_cert":"C","tls_key":"K","dns_env":"A=1"},' + $base + '}'
    'short-id' = '{"protocol":"vless","tls":2,"tls_settings":{"short_id":"s1","short_ids":[],"server_name":"one.com"},' + $base + '}'
    'deep' = '{"protocol":"vless","x":' + ('[' * 50) + (']' * 50) + ',' + $base + '}'
    'base-str' = '{"base_config":"x"}'; 'tls-str' = '{"tls_settings":"x"}'; 'routes-num' = '{"routes":[5]}'
    'route-null' = '{"protocol":"vless","routes":[null,{"id":3,"action_value":"v"}],' + $base + '}'
    'action-num' = '{"routes":[{"action_value":5}]}'; 'enc-arr' = '{"encryption_settings":[]}'
    'padding-str' = '{"padding_scheme":"x"}'; 'trusted-num' = '{"trusted_x_forwarded_for":[1]}'
    'interval-overflow' = '{"protocol":"vless","base_config":{"push_interval":1e400}}'
    'tls-merge' = '{"protocol":"vless","tls_settings":{"dest":"d","short_id":"s"},"tls_settings":{"short_id":"t"},' + $base + '}'
    'base-merge' = '{"protocol":"vless","base_config":{"push_interval":7},"base_config":{"pull_interval":8}}'
    'routes-dup' = '{"protocol":"vless","routes":[{"id":1},{"id":2}],"routes":[{"action":"a"}],' + $base + '}'
    'bool-null' = '{"protocol":"tuic","zero_rtt_handshake":null,"ignore_client_bandwidth":false,' + $base + '}'
    'xver-01' = '{"tls_settings":{"xver":"01"}}'; 'xver-dot' = '{"tls_settings":{"xver":"1.0"}}'
    'xver-max' = '{"protocol":"vless","tls_settings":{"xver":"18446744073709551615"},' + $base + '}'
    'xver-over' = '{"tls_settings":{"xver":"18446744073709551616"}}'; 'xver-bool' = '{"tls_settings":{"xver":true}}'
    'xver-exp' = '{"tls_settings":{"xver":"1e2"}}'; 'xver-plus' = '{"tls_settings":{"xver":"+1"}}'
    'port-negzero' = '{"protocol":"vless","server_port":-0,' + $base + '}'
    'port-max' = '{"protocol":"vless","server_port":9223372036854775807,' + $base + '}'
    'port-over' = '{"server_port":9223372036854775808}'; 'port-under' = '{"server_port":-9223372036854775809}'
    'kelvin' = '{"protocol":"vless","encryption_settings":{"private_Key":"K"},' + $base + '}'
    'long-s' = '{"protocol":"vless","ſerver_port":5,' + $base + '}'
    'certinfo-num' = '{"CertInfo":5}'; 'certinfo-obj' = '{"protocol":"vless","certinfo":{"CertMode":"x","DNSEnv":{"a":"b"}},' + $base + '}'
    'certinfo-dnsenv' = '{"certinfo":{"DNSEnv":{"a":1}}}'
    'first-of-many' = '{"tls":"a","tls_settings":{"xver":1},"routes":5}'
    'nested-before-syntax' = '{"server_port":"x",'
    'top-bool' = 'true'; 'top-num' = '5'
}
foreach ($k in $bodies.Keys) { Case "n-body-$k" @(, (Step node $bodies[$k])) }
function AHex($s) { ([BitConverter]::ToString([Text.Encoding]::UTF8.GetBytes($s)) -replace '-', '').ToLower() }
Case 'n-body-badutf8' @(, (HexStep node ((AHex '{"protocol":"vless","listen_ip":"') + 'ff61' + (AHex ('",' + $base + '}')))))

# ---- node config: intervals
$iv = [ordered]@{
    'int' = '60'; 'frac' = '60.9'; 'neg' = '-1.5'; 'exp' = '1e3'; 'str' = '"60"'; 'plus' = '"+60"'; 'negstr' = '"-5"'
    'spacestr' = '" 60"'; 'decstr' = '"60.0"'; 'expstr' = '"1e3"'; 'hexstr' = '"0x10"'; 'emptystr' = '""'
    'bigstr' = '"99999999999999999999"'; 'huge' = '1e300'; 'big' = '9.3e9'; 'bool' = 'true'; 'obj' = '{}'; 'arr' = '[]'; 'null' = 'null'
    'zero' = '0'; 'negzero' = '-0'
}
foreach ($k in $iv.Keys) {
    Case "n-interval-$k" @(, (Step node ('{"protocol":"vmess","base_config":{"push_interval":' + $iv[$k] + ',"pull_interval":5}}')))
}
Case 'n-base-missing' @(, (Step node '{"protocol":"vmess"}'))
Case 'n-base-null' @(, (Step node '{"protocol":"vmess","base_config":null}'))
Case 'n-base-empty' @(, (Step node '{"protocol":"vmess","base_config":{}}'))
Case 'n-base-missing-badproto' @(, (Step node '{"protocol":"socks"}'))

# ---- URLs and query
Case 'n-host-slash' @(, (Step node $vless)) (Node @{ ApiHost = '@HOST/' })
Case 'n-host-path' @(, (Step node $vless)) (Node @{ ApiHost = '@HOST/sub/' })
Case 'n-token-escape' @(, (Step node $vless)) (Node @{ ApiKey = 't ok&=/+' + [char]0xe9 + '~*'; NodeID = -7 })
Case 'n-cookie' @((Step node $vless 200 @{ 'Set-Cookie' = 'sess=abc; Path=/' }), (Step user '{"users":[]}'), (Step alive '{}'), @{ call = 'push'; push = @{ '1' = @(1, 2) } })

# ---- user list: msgpack
$mp = @{ 'Content-Type' = 'application/x-msgpack' }
$u1 = '84a26964' + '01' + 'a475756964a27531' + 'ab73706565645f6c696d6974' + '64' + 'ac6465766963655f6c696d6974' + '03'
$hexes = [ordered]@{
    'basic' = '81a5757365727391' + $u1
    'two' = '81a5757365727392' + $u1 + '84a26964cd0100a475756964c4027532ab73706565645f6c696d6974c0ac6465766963655f6c696d6974ff'
    'widths' = '81a5757365727394' + '81a26964ccff' + '81a26964ce00010000' + '81a26964cfffffffffffffffff' + '81a26964d080'
    'nil' = 'c0'; 'empty-map' = '80'; 'empty-body' = ''; 'users-nil' = '81a5757365727' + '3c0'
    'Users-key' = '81a5557365727391' + $u1; 'empty-users' = '81a5757365727390'
    'unknown-key' = '82a178a179a5757365727391' + $u1
    'array-user' = '81a57573657273919401a2753100' + '00'
    'float-id' = '81a5757365727391' + '81a26964ca3f800000'
    'str-id' = '81a5757365727391' + '81a26964a131'
    'int-uuid' = '81a5757365727391' + '81a47575696405'
    'users-map' = '81a5757365727381a16101'
    'top-array' = '9101'; 'int-key' = '810101'; 'truncated' = '81a57573'
    'trailing' = '81a5757365727391' + $u1 + 'ffff'
    'array-user-3' = '81a5757365727391' + '9301a2753100'
}
foreach ($k in $hexes.Keys) { Case "u-mp-$k" @(, (HexStep user $hexes[$k] $mp)) }
Case 'u-mp-etag' @((HexStep user $hexes['basic'] @{ 'Content-Type' = 'application/x-msgpack; charset=x'; ETag = 'W/"u1"' }), (Step user '' 304), (Step user '{"users":[{"id":9}]}'), (Step user '{"users":[]}'))
Case 'u-mp-ctype-case' @(, (HexStep user $hexes['basic'] @{ 'Content-Type' = 'Application/X-Msgpack' }))

# ---- user list: JSON
$uj = [ordered]@{
    'empty' = ''; 'space' = '  '; 'emptyobj' = '{}'; 'Users' = '{"Users":[{"id":1}]}'; 'empty-arr' = '{"users":[]}'
    'basic' = '{"users":[{"id":1,"uuid":"a","speed_limit":10,"device_limit":2},{"id":2,"uuid":"b"}]}'
    'nested' = '{"data":{"users":[{"id":7}]}}'; 'value' = '["users",[{"id":5}]]'; 'msg' = '{"msg":"users","x":[1]}'
    'null' = '{"users":null}'; 'obj' = '{"users":{}}'; 'str' = '{"users":"x"}'; 'escaped' = '{"users":[{"id":3}]}'
    'html' = '<html>x</html>'; 'dup-outer' = '{"a":1,"a":2,"users":[]}'; 'dup-inner' = '{"users":[{"id":1,"id":2}]}'
    'eof' = '{"users":[{"id":1}'; 'comma' = '{"users":[{"id":1},]}'; 'unclosed' = '{"users":[{"id":1}]'
    'garbage' = '{"users":[{"id":1}] trailing garbage'; 'bad-after' = '{"users":[{"id":1}],"x":}'
    'ID' = '{"users":[{"ID":1}]}'; 'id-str' = '{"users":[{"id":"1"}]}'; 'id-frac' = '{"users":[{"id":1.5}]}'
    'id-dot0' = '{"users":[{"id":1.0}]}'; 'id-exp' = '{"users":[{"id":1e2}]}'; 'id-big' = '{"users":[{"id":99999999999999999999}]}'
    'bool' = '{"users":[{"device_limit":true}]}'; 'arr-elem' = '{"users":[[1]]}'; 'surrogate' = '{"users":[{"uuid":"\ud800"}]}'
    'surrogate-before' = '{"a":"\ud800","users":[]}'; 'nulls' = '{"users":[{"id":null,"uuid":null},null]}'
    'unknown' = '{"users":[{"id":1,"zzz":{"a":[1]}}]}'; 'neg' = '{"users":[{"id":-5,"speed_limit":-1}]}'
    'number-top' = '1'; 'scalar-elem' = '{"users":[1]}'
}
foreach ($k in $uj.Keys) { Case "u-json-$k" @(, (Step user $uj[$k] 200 @{ 'Content-Type' = 'application/json' })) }
Case 'u-json-badutf8' @(, (HexStep user ('7b227573657273223a5b7b2275756964223a22' + 'ff' + '227d5d7d')))
Case 'u-json-500' @((Step user '' 500), (Step user '{"users":[{"id":1}]}' 200 @{ ETag = '"u"' }), (Step user '{"users":[{"id":1}]}' 200))

# ---- alive list
$al = [ordered]@{
    'basic' = '{"alive":{"1":2,"3":4}}'; 'emptyobj' = '{}'; 'null' = '{"alive":null}'; 'case' = '{"ALIVE":{"1":2}}'
    'lead0' = '{"alive":{"01":2}}'; 'dup' = '{"alive":{"1":2},"alive":{"3":4}}'; 'empty' = ''; 'x' = '{"alive":{"x":1}}'
    'space' = '{"alive":{" 1":2}}'; 'str' = '{"alive":{"1":"2"}}'; 'frac' = '{"alive":{"1":2.5}}'; 'arr' = '{"alive":[]}'
    'top-arr' = '[1]'; 'neg' = '{"alive":{"-1":-2}}'; 'trailing' = '{"alive":{}}x'
}
foreach ($k in $al.Keys) { Case "a-$k" @(, (Step alive $al[$k])) }
Case 'a-500' @(, (Step alive '{"alive":{"1":2}}' 500))
Case 'a-399' @(, (Step alive '{"alive":{"1":2}}' 399))
Case 'a-304' @(, (Step alive '' 304))
Case 'a-print-then' @((Step alive 'oops'), (Step alive 'oops'))

# ---- reports
Case 'r-push' @(, @{ call = 'push'; push = [ordered]@{ '1' = @(0, 0); '10' = @(1, 2); '2' = @(667, 5810); '-3' = @(9007199254740993, -1) } })
Case 'r-push-empty' @(, @{ call = 'push'; push = @{} })
Case 'r-push-500' @(, @{ call = 'push'; push = @{ '5' = @(1, 1) }; status = 500; body = 'x' })
Case 'r-online' @(, @{ call = 'online'; online = [ordered]@{ '10' = @('<a&b>', ([string][char]0x2028) + 'x'); '2' = @('127.0.0.1', '::1'); '3' = @() } })
Case 'r-online-empty' @(, @{ call = 'online'; online = @{} })

# ---- transport: redirects, gzip, refused, timeouts, closed connections
Case 't-redirect-302' @((Step node '' 302 @{ Location = '/moved/here?x=1' }), @{ skip = $true; body = $vless }, (Step node $vless 200))
Case 't-redirect-abs' @((Step user '' 301 @{ Location = '@HOST/u2'; 'Set-Cookie' = 'r=1' }), @{ skip = $true; body = '{"users":[{"id":4}]}' }, (Step user '' 304))
Case 't-redirect-post-303' @(@{ call = 'push'; push = @{ '1' = @(1, 2) }; status = 303; headers = @{ Location = '/done' } }, @{ skip = $true; body = 'ok' })
Case 't-redirect-post-307' @(@{ call = 'online'; online = @{ '1' = @('a') }; status = 307; headers = @{ Location = 'again' } }, @{ skip = $true; body = 'ok' })
Case 't-redirect-noloc' @(, (Step alive '{"alive":{"1":1}}' 302))
$loop = @((Step node '' 302 @{ Location = '/r0' })); for ($k = 1; $k -lt 10; $k++) { $loop += @{ skip = $true; status = 302; headers = @{ Location = "/r$k" } } }
Case 't-redirect-loop' $loop
$gz = New-Object IO.MemoryStream; $z = New-Object IO.Compression.GZipStream($gz, [IO.Compression.CompressionMode]::Compress); $bytes = [Text.Encoding]::UTF8.GetBytes($vless); $z.Write($bytes, 0, $bytes.Length); $z.Close()
$gzHex = ([BitConverter]::ToString($gz.ToArray()) -replace '-', '').ToLower()
Case 't-gzip' @(, @{ call = 'node'; body_hex = $gzHex; headers = @{ 'Content-Encoding' = 'gzip' } })
Case 't-gzip-bad' @(, @{ call = 'node'; body = 'not gzip'; headers = @{ 'Content-Encoding' = 'gzip' } })
Case 't-refused' @((Step node $vless), (Step user '{}'), (Step alive '{}'), @{ call = 'push'; push = @{ '1' = @(1, 1) } }) (Node @{ ApiHost = 'http://127.0.0.1:1' })
Case 't-timeout' @(@{ call = 'node'; body = $vless; delay_ms = 1500 }, @{ call = 'alive'; body = '{}'; delay_ms = 1500 }, @{ call = 'alive'; body = '{"alive":{"2":3}}' }) (Node @{ Timeout = 1 })
Case 't-closed' @(@{ call = 'node'; close = $true }, @{ call = 'alive'; close = $true }, (Step node $vless))
Case 't-retry-closed' @(@{ call = 'user'; close = $true }, @{ skip = $true; body = '{"users":[{"id":8}]}' }) (Node @{ RetryCount = 1 })

# ---- retry < 0: nothing is sent
Case 'retry-neg' @((Step node $vless), (Step user '{}'), (Step alive '{}'), @{ call = 'push'; push = @{ '1' = @(1, 1) } }) (Node @{ RetryCount = -1 })

[IO.File]::WriteAllText($out, ($lines -join "`n") + "`n", (New-Object Text.UTF8Encoding $false))
"$($lines.Count) cases -> $out"
