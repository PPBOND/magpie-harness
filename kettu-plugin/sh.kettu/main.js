// @ts-check
/// <reference types="@kettuai/plugin-api" />

// Registers the harness as an agent with what the settings say, and again when they change. Kettu
// keeps what was registered, so the agent is there before this script runs.

const AGENT = 'magpie'
const LOCAL = /^http:\/\/(localhost|127\.\d+\.\d+\.\d+|\[::1\])(:\d+)?(\/|$)/i

const TEXTS = {
  en: {
    insecure: 'The gateway address needs HTTPS',
    missing: 'The program was not found',
    setup: 'Finding Magpie or installing it from GitHub…',
    failed: 'Check PowerShell 7 and GitHub access, or select the program.',
    noShell: 'PowerShell 7 not found. Store installs also need Node.js. You can select the program instead.',
    unverified: 'Could not verify Magpie. Select a trusted program.',
  },
  zh: {
    insecure: '网关地址需要使用 HTTPS',
    missing: '找不到指定的程序',
    setup: '正在查找 Magpie，缺失时从 GitHub 安装…',
    failed: '自动安装失败，请检查 PowerShell 7 和 GitHub 连接，或手动选择程序。',
    noShell: '未找到 PowerShell 7。商店版还需要 Node.js，也可直接选择程序。',
    unverified: '无法验证 Magpie，未替换程序。请手动选择可信程序。',
  },
}

/** The harness ties its data to one address and protocol, so each pair gets a profile.
 * @param {string} gateway
 * @param {string} protocol
 */
function profile(gateway, protocol) {
  const address = gateway.toLowerCase().replace(/^https?:\/\//, '').replace(/[^a-z0-9]+/g, '-')
  return `kettu-${address.slice(0, 60)}-${protocol}`
}

// Fixed script: no settings, project paths or gateway credentials go into PowerShell.
const SETUP = String.raw`
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
if (!$IsWindows -or $PSVersionTable.PSVersion.Major -lt 7 -or
    [Runtime.InteropServices.RuntimeInformation]::OSArchitecture -ne 'X64') { exit 10 }
$dir = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'Programs\ArcoMagpie'
$exe = Join-Path $dir 'arco-magpie.exe'
$receipt = Join-Path $dir 'release.json'
# Pinned release digests allow offline discovery without trusting a name on PATH.
$known = @(
    '30ce453707c667b309592e51d072427b1cfb90bf66f7cd842564064a83e14956'
    '5829c3ed7567a1212614b8a1468f379ed2805fbfcb34f4d421cbd577daba38ea'
)
$paths = @($exe) + @(Get-Command -Name arco-magpie.exe -CommandType Application -All -ErrorAction SilentlyContinue | ForEach-Object Source)
$found = @{}
foreach ($path in $paths) {
    if (!$path -or $found.ContainsKey($path) -or !(Test-Path -LiteralPath $path -PathType Leaf)) { continue }
    $file = Get-Item -LiteralPath $path
    if ($file.LinkType -or $file.Length -gt 128MB) { continue }
    $hash = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash
    if ($known -contains $hash) { Write-Output $file.FullName; return }
    $found[$path] = $hash
}
$release = Invoke-RestMethod -Uri 'https://api.github.com/repos/PPBOND/magpie-harness/releases/latest' -UserAgent 'Kettu-Magpie' -TimeoutSec 15
if ($release.draft -or $release.prerelease -or $release.tag_name -cnotmatch '^v([0-9]+\.[0-9]+\.[0-9]+)$') { exit 11 }
$version = $Matches[1]
$asset = @($release.assets | Where-Object { $_.name -ceq 'arco-magpie.exe' })
if ([version]$version -lt [version]'0.6.0' -or $asset.Count -ne 1 -or
    $asset[0].size -le 0 -or $asset[0].size -gt 128MB -or
    $asset[0].digest -cnotmatch '^sha256:([0-9a-f]{64})$') { exit 11 }
$digest = $Matches[1]
foreach ($path in $paths) {
    if ($found[$path] -eq $digest) { Write-Output $path; return }
}
if (Test-Path -LiteralPath $exe) { exit 12 }
[void][IO.Directory]::CreateDirectory($dir)
$temp = Join-Path $dir ([IO.Path]::GetRandomFileName())
$record = "$temp.json"
try {
    $url = "https://github.com/PPBOND/magpie-harness/releases/download/v$version/arco-magpie.exe"
    Invoke-WebRequest -Uri $url -OutFile $temp -TimeoutSec 90
    if ((Get-Item -LiteralPath $temp).Length -ne $asset[0].size -or
        (Get-FileHash -LiteralPath $temp -Algorithm SHA256).Hash -ne $digest) { exit 11 }
    @{version=$version;digest=$digest} | ConvertTo-Json -Compress | Set-Content -LiteralPath $record -Encoding utf8NoBOM
    [IO.File]::Move($temp, $exe, $false)
    [IO.File]::Move($record, $receipt, $true)
    Write-Output $exe
} finally {
    [IO.File]::Delete($temp)
    [IO.File]::Delete($record)
}
`

// A Microsoft Store execution alias can launch even when stat() returns EACCES.
// Node passes the same arguments to PowerShell 7 without a command shell.
const STORE_LAUNCH = String.raw`
const path = require('node:path')
const exe = path.join(process.env.LOCALAPPDATA, 'Microsoft', 'WindowsApps',
  'Microsoft.PowerShell_8wekyb3d8bbwe', 'pwsh.exe')
const result = require('node:child_process').spawnSync(exe, process.argv.slice(1),
  { stdio: 'inherit', windowsHide: true })
process.exitCode = result.status ?? 10
`

async function setup() {
  const args = ['-NoLogo', '-NoProfile', '-NonInteractive', '-Command', SETUP]
  const timeoutMs = 120000
  try {
    return await kettu.call('process.run', { command: 'pwsh.exe', args, timeoutMs })
  } catch (error) {
    if (!/no program pwsh\.exe|ENOENT/i.test(String(error))) return null
    return kettu.call('process.run', {
      command: 'node.exe',
      args: ['-e', STORE_LAUNCH, '--', ...args],
      timeoutMs,
    }).catch(() => null)
  }
}

/** @param {number} revision */
async function register(revision) {
  /** @param {string} key */
  const text = async (key) => String((await kettu.call('settings.get', key)) ?? '').trim()
  const [program, gateway, protocol, models] = await Promise.all(
    ['program', 'gateway', 'protocol', 'models'].map(text),
  )
  const say = TEXTS[(await kettu.call('app.locale')).startsWith('zh') ? 'zh' : 'en']
  // While something is missing, Kettu itself says that the plugin needs setup.
  if (!gateway) {
    await kettu.call('agents.unregister', AGENT)
    await kettu.call('status.set', null)
    return
  }
  if (!/^https:\/\//i.test(gateway) && !LOCAL.test(gateway)) {
    await kettu.call('agents.unregister', AGENT)
    await kettu.call('status.set', say.insecure)
    return
  }
  // Without its key an agent that is there stays, so that its sessions are not told it is gone.
  if ((await kettu.call('settings.secret', 'apiKey')) === null) return
  let command = program
  if (!command) {
    await kettu.call('status.set', say.setup)
    const result = await setup()
    // Settings can change while the download is in flight.
    if (revision !== current) return
    const path = result?.stdout.trim() || ''
    if (!result || result.timedOut || result.exitCode !== 0 || !/^[a-z]:\\[^\r\n]+\\arco-magpie\.exe$/i.test(path)) {
      await kettu.call('agents.unregister', AGENT)
      const code = result?.exitCode
      const message = !result || code === 10 ? say.noShell : code === 11 || code === 12 ? say.unverified : say.failed
      await kettu.call('status.set', message)
      return
    }
    command = path
  }
  const { available } = await kettu.call('agents.register', {
    id: AGENT,
    name: 'Magpie',
    command,
    args: ['acp'],
    env: {
      MAGPIE_BASE_URL: gateway,
      MAGPIE_API_KEY: { secret: 'apiKey' },
      MAGPIE_PROTOCOL: protocol || 'auto',
      ARCO_MAGPIE_PROFILE: profile(gateway, protocol || 'auto'),
      ...(models ? { MAGPIE_MODELS: models } : {}),
    },
  })
  await kettu.call('status.set', available ? null : say.missing)
}

// One at a time, so that the last change wins.
let work = Promise.resolve()
let current = 0
function sync() {
  const revision = ++current
  work = work.then(() => revision === current ? register(revision) : undefined)
    .catch(() => console.error('Magpie registration failed'))
  return work
}

kettu.on('settings.changed', sync)
sync()
