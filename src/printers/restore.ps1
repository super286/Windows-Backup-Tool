# All input is data. Only the embedded commands use the local PrintManagement module.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$WarningPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$env:PSModulePath = [IO.Path]::Combine($PSHOME, 'Modules')
Import-Module ([IO.Path]::Combine($env:PSModulePath, 'PrintManagement', 'PrintManagement.psd1'))
function Same($a,$b) { [string]::Equals([string]$a,[string]$b,[StringComparison]::OrdinalIgnoreCase) }
function Exact($items,$name) {
    $matches = @($items | Where-Object { Same $_.Name $name })
    if ($matches.Count -gt 1) { throw 'Windows returned ambiguous names.' }
    if ($matches.Count -eq 1) { $matches[0] }
}
function PrinterDriver { Exact @(Get-PrinterDriver -PrinterEnvironment 'Windows x64') $r.driver }
function PrinterQueue { Exact @(Get-Printer) $r.name }
function PrinterPort { Exact @(Get-PrinterPort) $r.port }
function CheckPort($p) {
    if (!$p) {
        if ($r.kind -eq 'existing') { throw '新機沒有指定的本機連接埠。請先連接裝置或建立對應連接埠。' }
        return
    }
    if ($r.kind -eq 'existing') {
        if ($r.monitor -and !(Same $p.PortMonitor $r.monitor)) { throw '同名本機連接埠的監視器不同。' }
        if ([string]$p.PrinterHostAddress -or $p.CimClass.CimClassName -eq 'MSFT_TCPIPPrinterPort') { throw '同名連接埠並非預期本機類型。' }
        return
    }
    if (!(Same $p.PrinterHostAddress $r.host) -or
        $p.CimClass.CimClassName -ne 'MSFT_TCPIPPrinterPort') { throw '同名連接埠的類型或主機位址不同。' }
    $protocol = [string]$p.Protocol
    if ($r.kind -eq 'raw' -and ($protocol -notin '1','Raw' -or [int]$p.PortNumber -ne [int]$r.number)) {
        throw '同名 TCP/IP 連接埠的通訊協定或埠號不同。'
    }
    if ($r.kind -eq 'lpr' -and ($protocol -notin '2','Lpr' -or
        ([string]$p.LprQueueName -cne [string]$r.lpr) -or ([bool]$p.LprByteCounting -ne [bool]$r.byte_counting))) {
        throw '同名 LPR 連接埠的佇列或位元組計數設定不同。'
    }
}
function CheckQueue($q) {
    if ($q -and (!(Same $q.DriverName $r.driver) -or !(Same $q.PortName $r.port) -or [string]$q.Type -notin 'Local','0')) {
        throw '同名佇列已存在，驅動、連接埠或佇列類型與備份不同，已保留現況。'
    }
}
function CheckDriver($d) {
    if (!$d) { return '' }
    $actualInf = [IO.Path]::GetFileName([string]$d.InfPath)
    if (!(Same $actualInf $r.inf_name) -or !(Same $d.Provider $r.provider)) {
        throw "同名驅動的 INF 或提供者不同，保留現有驅動（新機 $actualInf / $($d.Provider)，備份 $($r.inf_name) / $($r.provider)）。"
    }
    if (!(Same $d.DriverVersion $r.version)) {
        if ((Same $d.Provider 'Microsoft') -and $actualInf -match '^(ntprint|prnms[0-9]{3})\.inf$') {
            return "Windows 隨附相容驅動版本為 $($d.DriverVersion)，備份版本為 $($r.version)"
        }
        throw "同名驅動版本不同，保留現有版本 $($d.DriverVersion)，備份版本為 $($r.version)。"
    }
    return ''
}
function Done($state,$detail) {
    [Console]::Write((ConvertTo-Json -InputObject @{state=$state;detail=$detail;will_create=(!$only -and !$q)} -Compress))
}
$steps = [Collections.Generic.List[string]]::new()
try {
    $r = ConvertFrom-Json -InputObject $env:PC_TRANSFER_PRINTER_DATA
    $action = $env:PC_TRANSFER_PRINTER_ACTION
    $only = $r.kind -eq 'driver_only'
    $q = $null
    $p = $null
    if (!$only) {
        $q = PrinterQueue
        CheckQueue $q
        $p = PrinterPort
        if (!$p -and $r.kind -eq 'existing') {
            Done 'manual' '新機沒有備份所用的本機連接埠'
            exit 0
        }
        CheckPort $p
    }
    $driver = PrinterDriver
    $versionNote = CheckDriver $driver
    if ($versionNote) { $steps.Add($versionNote) }
    if ($driver) { $steps.Add('沿用新機已登錄且相符的驅動') }
    if ($driver -and ($only -or ($q -and $p))) {
        if (!$only) { $steps.Add('沿用相符的既有佇列與連接埠') }
        Done 'existing' ($steps -join '；')
        exit 0
    }
    if ($action -eq 'inspect') {
        if (!$driver) { Done 'driver' '' } else { Done 'ready' '' }
        exit 0
    }
    if ($action -ne 'apply') { throw '未知印表機操作' }
    if (!$driver) {
        $inf = $env:PC_TRANSFER_PRINTER_INF
        if (!$inf) { throw '缺少可登錄的本機驅動存放區 INF。' }
        $steps.Add('已確認 Windows 驅動存放區套件')
        Add-PrinterDriver -Name $r.driver -InfPath $inf -PrinterEnvironment 'Windows x64'
        $steps.Add('已執行 Windows 列印驅動登錄')
        $driver = PrinterDriver
        if (!$driver -or !(Same $driver.InfPath $inf)) { throw 'Windows 未登錄與核准 INF 相符的驅動名稱。' }
        $versionNote = CheckDriver $driver
        if ($versionNote) { $steps.Add($versionNote) }
    }
    if ($only) { Done 'complete' ($steps -join '；'); exit 0 }
    if (!$p) {
        if ($r.kind -eq 'raw') {
            Add-PrinterPort -Name $r.port -PrinterHostAddress $r.host -PortNumber $r.number
        } elseif ($r.kind -eq 'lpr') {
            Add-PrinterPort -Name $r.port -LprHostAddress $r.host -LprQueueName $r.lpr -LprByteCounting:([bool]$r.byte_counting)
        } else { throw '無法建立此類連接埠。' }
        $steps.Add('已建立標準 TCP/IP 連接埠（SNMP 使用新機設定）')
        $p = PrinterPort
        if (!$p) { throw 'Windows 未建立指定連接埠。' }
        CheckPort $p
    } else { $steps.Add('沿用既有連接埠') }
    $q = PrinterQueue
    CheckQueue $q
    if (!$q) {
        Add-Printer -Name $r.name -DriverName $r.driver -PortName $r.port
        $steps.Add('已建立本機佇列')
    } else { $steps.Add('沿用既有佇列') }
    $q = PrinterQueue
    if (!$q -or !(PrinterDriver)) { throw 'Windows 未回報預期的佇列與驅動。' }
    CheckQueue $q
    Done 'complete' ($steps -join '；')
} catch {
    $previous = if ($steps.Count) { '。已完成階段：' + ($steps -join '；') } else { '' }
    [Console]::Error.Write($_.Exception.Message + $previous)
    exit 1
}