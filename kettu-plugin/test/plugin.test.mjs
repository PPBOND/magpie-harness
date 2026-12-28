import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { mkdtempSync, readFileSync, readdirSync, rmdirSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { loadPlugin } from '@kettuai/plugin-api/testing'

const PROGRAM = 'C:\\Programs\\ArcoMagpie\\arco-magpie.exe'
const load = (settings, options = {}) =>
  loadPlugin(path.resolve(import.meta.dirname, '..'), {
    settings: { program: PROGRAM, gateway: 'https://gw.example.com', ...settings },
    secrets: { apiKey: 'k' },
    ...options,
  })
const settle = () => new Promise((resolve) => setTimeout(resolve, 50))

test('registers the harness with its key by name only', async () => {
  const plugin = load()
  await settle()
  const agent = plugin.agents.get('magpie')
  assert.equal(plugin.commands.length, 0)
  assert.equal(agent.command, PROGRAM)
  assert.deepEqual(agent.args, ['acp'])
  assert.deepEqual(agent.env, {
    MAGPIE_BASE_URL: 'https://gw.example.com',
    MAGPIE_API_KEY: { secret: 'apiKey' },
    MAGPIE_PROTOCOL: 'auto',
    ARCO_MAGPIE_PROFILE: 'kettu-gw-example-com-auto',
  })
})

test('auto setup uses a fixed PowerShell 7 command without gateway settings', async () => {
  const plugin = load({program: ''}, {
    secrets: {apiKey: 'example-test-secret'},
    processRun: () => ({stdout: PROGRAM + '\r\n'}),
  })
  await settle()
  assert.equal(plugin.commands.length, 1)
  const command = plugin.commands[0]
  assert.equal(command.command, 'pwsh.exe')
  assert.doesNotMatch(JSON.stringify(command), /gw\.example\.com|example-test-secret/)
  assert.equal(plugin.agents.get('magpie').command, PROGRAM)
  assert.equal(plugin.statuses.at(-1), null)
})

test('Windows setup rejects a bad digest and preserves an unknown installation', {
  skip: process.platform !== 'win32' || process.arch !== 'x64',
}, async () => {
  const plugin = load({program: ''}, {processRun: () => ({stdout: PROGRAM})})
  await settle()
  const root = mkdtempSync(path.join(tmpdir(), 'magpie-setup-'))
  const dir = path.join(root, 'Programs', 'ArcoMagpie')
  const file = path.join(dir, 'arco-magpie.exe')
  const args = [...plugin.commands[0].args]
  const source = args.pop()
  assert.ok(source.includes("[Environment]::GetFolderPath('LocalApplicationData')"))
  const setup = source.replace("[Environment]::GetFolderPath('LocalApplicationData')", '$env:TEST_ROOT')
  const mocks = `
    $env:PATH = $PSHOME
    function Invoke-RestMethod {
      @{tag_name='v0.6.2'; assets=@(@{name='arco-magpie.exe'; size=3; digest='sha256:' + ('0' * 64)})}
    }
    function Invoke-WebRequest { param($Uri, $OutFile, $TimeoutSec)
      [IO.File]::WriteAllText($OutFile, 'bad')
    }
  `
  const run = () => spawnSync('pwsh.exe',
    [...args, mocks + setup], {env: {...process.env, TEST_ROOT: root}, encoding: 'utf8'})
  const bad = run()
  assert.equal(bad.status, 11, bad.stderr)
  assert.deepEqual(readdirSync(dir), [])
  writeFileSync(file, 'keep')
  const existing = run()
  assert.equal(existing.status, 12, existing.stderr)
  assert.equal(readFileSync(file, 'utf8'), 'keep')
  rmSync(file)
  for (const folder of [dir, path.dirname(dir), root]) {
    assert.deepEqual(readdirSync(folder), [])
    rmdirSync(folder)
  }
})

test('missing settings, invalid responses and failed downloads cannot register a program', async () => {
  const noKey = load({program: ''}, {secrets: {}})
  const noAddress = load({program: '', gateway: ''})
  const failed = [
    {exitCode: 11, stdout: PROGRAM}, {timedOut: true, stdout: PROGRAM},
    {stdout: 'arco-magpie.exe'}, {stdout: PROGRAM + '\n' + PROGRAM},
  ].map(result => load({program: ''}, {processRun: () => result}))
  await settle()
  for (const plugin of [noKey, noAddress]) assert.equal(plugin.commands.length, 0)
  for (const plugin of failed) {
    assert.equal(plugin.agents.size, 0)
    assert.ok(plugin.statuses.at(-1))
  }
})

test('Store alias fallback forwards the same fixed arguments only on lookup failure', async () => {
  const plugin = load({program: ''}, {processRun: ({command}) => {
    if (command === 'pwsh.exe') throw new Error('There is no program pwsh.exe: name one that a terminal finds')
    return {stdout: PROGRAM}
  }})
  const denied = load({program: ''}, {processRun: () => {throw new Error('Permission denied')}})
  await settle()
  assert.equal(plugin.commands.length, 2)
  const [primary, fallback] = plugin.commands
  assert.equal(fallback.command, 'node.exe')
  assert.deepEqual(fallback.args.slice(3), primary.args)
  assert.equal(plugin.agents.get('magpie').command, PROGRAM)
  assert.equal(denied.commands.length, 1)
  assert.equal(denied.agents.size, 0)
})

test('a manual path selected during discovery wins', async () => {
  let done
  const plugin = load({program: ''}, {processRun: () => new Promise(resolve => {done = resolve})})
  await settle()
  const other = 'C:\\Custom\\magpie.exe'
  plugin.setSetting('program', other)
  const changed = plugin.emit('settings.changed', {key:'program', secret:false, value:other})
  done({stdout:PROGRAM})
  await changed
  await settle()
  assert.equal(plugin.agents.get('magpie').command, other)
})

test('follows its settings, with a profile for each address and protocol', async () => {
  const plugin = load()
  await settle()
  plugin.setSetting('protocol', 'openai-responses')
  plugin.setSetting('models', ' a/b,c ')
  await plugin.emit('settings.changed', { key: 'models', secret: false, value: ' a/b,c ' })
  await settle()
  const { env } = plugin.agents.get('magpie')
  assert.equal(env.ARCO_MAGPIE_PROFILE, 'kettu-gw-example-com-openai-responses')
  assert.equal(env.MAGPIE_MODELS, 'a/b,c')
  assert.match(env.ARCO_MAGPIE_PROFILE, /^[a-z0-9][a-z0-9_-]{0,99}$/)
})

test('adds nothing without a key or over plain HTTP elsewhere', async () => {
  const keyless = load({}, { secrets: {} })
  const plain = load({ gateway: 'http://gw.example.com' }, { locale: 'zh-CN' })
  const local = load({ gateway: 'http://127.0.0.1:8080/v1' })
  await settle()
  assert.equal(keyless.agents.size, 0)
  assert.equal(plain.agents.size, 0)
  assert.equal(plain.statuses.at(-1), '网关地址需要使用 HTTPS')
  assert.equal(local.agents.size, 1)
})

test('a key that is taken away leaves the agent, and a cleared address does not', async () => {
  const plugin = load()
  await settle()
  plugin.setSecret('apiKey', null)
  await plugin.emit('settings.changed', { key: 'apiKey', secret: true, value: null })
  await settle()
  assert.equal(plugin.agents.size, 1)
  plugin.setSetting('gateway', '')
  await plugin.emit('settings.changed', { key: 'gateway', secret: false, value: '' })
  await settle()
  assert.equal(plugin.agents.size, 0)
})
