import assert from 'node:assert/strict'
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
  assert.equal(agent.command, PROGRAM)
  assert.deepEqual(agent.args, ['acp'])
  assert.deepEqual(agent.env, {
    MAGPIE_BASE_URL: 'https://gw.example.com',
    MAGPIE_API_KEY: { secret: 'apiKey' },
    MAGPIE_PROTOCOL: 'auto',
    ARCO_MAGPIE_PROFILE: 'kettu-gw-example-com-auto',
  })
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
