# Captures, read-only, the five cmdlet outputs the Windows backend parses, as the JSON the backend
# receives, so the synthetic fixtures can be replaced with what a real host printed. It changes no
# adapter, address, route or forwarding setting. The output holds MAC and IP addresses, so keep it
# private.
# usage: powershell -NoProfile -File capture-windows.ps1 <output-dir>
param([Parameter(Mandatory = $true)][string]$Out)

New-Item -ItemType Directory -Force $Out | Out-Null

function Capture([string]$Name, [string]$Script) {
    try {
        Invoke-Expression $Script | ConvertTo-Json -Depth 4 | Out-File -Encoding utf8 (Join-Path $Out $Name)
    } catch {
        "error: $_" | Out-File -Encoding utf8 (Join-Path $Out $Name)
    }
}

# The same queries as crates/link-windows, so a fixture is the backend's exact input.
Capture 'adapters.json' 'Get-NetAdapter | Select-Object Name,InterfaceDescription,ifIndex,Status,LinkSpeed,PhysicalMediaType'
Capture 'addresses.json' 'Get-NetIPAddress -AddressFamily IPv4 | Select-Object InterfaceIndex,IPAddress,PrefixLength,PrefixOrigin'
Capture 'default-routes.json' 'Get-NetRoute -AddressFamily IPv4 -DestinationPrefix 0.0.0.0/0 | Select-Object DestinationPrefix,NextHop,InterfaceIndex'
Capture 'owned-routes.json' 'Get-NetRoute -AddressFamily IPv4 | Where-Object { $_.DestinationPrefix -like ''*/32'' -and $_.NextHop -like ''169.254.*'' } | Select-Object DestinationPrefix,NextHop,InterfaceIndex'
Capture 'ip-interfaces.json' 'Get-NetIPInterface -AddressFamily IPv4 | Select-Object InterfaceIndex,Forwarding'

# How PhysicalMediaType prints for each adapter, physical and virtual, as plain text.
Get-NetAdapter -IncludeHidden | Format-Table Name,InterfaceDescription,PhysicalMediaType,Status -AutoSize |
    Out-String | Out-File -Encoding utf8 (Join-Path $Out 'physical-media-type.txt')

if (Get-Command linkctl -ErrorAction SilentlyContinue) {
    linkctl status --json 2>&1 | Out-File -Encoding utf8 (Join-Path $Out 'linkctl-status.json')
    linkctl diagnose 2>&1 | Out-File -Encoding utf8 (Join-Path $Out 'linkctl-diagnose.txt')
}

"captured into $Out"
