# Fixed inventory query. No input is evaluated as PowerShell code.
$ErrorActionPreference = 'Stop'
$WarningPreference = 'SilentlyContinue'
$ProgressPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$env:PSModulePath = [IO.Path]::Combine($PSHOME, 'Modules')
Import-Module ([IO.Path]::Combine($env:PSModulePath, 'PrintManagement', 'PrintManagement.psd1'))
function Rows($items, $fields) {
    foreach ($item in $items) {
        $row = [ordered]@{}
        foreach ($field in $fields) { $row[$field] = [string]$item.$field }
        $row
    }
}
try {
    if ((Get-Service Spooler).Status -ne 'Running') { throw 'Print Spooler is not running' }
    $queues = @(Get-Printer)
    $warnings = @()
    $ports = @()
    $drivers = @()
    $default = ''
    if ($queues.Count -gt 0) {
        try { $ports = @(Get-PrinterPort) } catch { $warnings += 'Get-PrinterPort: ' + $_.Exception.Message }
        try { $drivers = @(Get-PrinterDriver -PrinterEnvironment 'Windows x64') } catch { $warnings += 'Get-PrinterDriver: ' + $_.Exception.Message }
        try { $default = [string](Get-CimInstance Win32_Printer -Filter 'Default=True' -OperationTimeoutSec 12 | Select-Object -First 1).Name } catch { $warnings += 'Default printer: ' + $_.Exception.Message }
    }
    $queueFields = 'Name','DriverName','PortName','Shared','Published','ShareName','ComputerName','Location','Comment','PrintProcessor'
    $portFields = 'Name','Description','PortMonitor','PrinterHostAddress','PortNumber','Protocol','LprQueueName','LprByteCounting','SNMPEnabled','SNMPIndex'
    $driverFields = 'Name','InfPath','Manufacturer','Provider','DriverVersion','PrinterEnvironment','HardwareID','MajorVersion'
    $inventory = [ordered]@{
        queues = @(Rows $queues $queueFields)
        ports = @(Rows $ports $portFields)
        drivers = @(Rows $drivers $driverFields)
        default_printer = $default
        warnings = $warnings
    }
    [Console]::Write((ConvertTo-Json -Depth 5 -InputObject $inventory -Compress))
} catch {
    [Console]::Error.Write($_.Exception.Message)
    exit 1
}
