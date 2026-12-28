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
  },
  zh: {
    insecure: '网关地址需要使用 HTTPS',
    missing: '找不到指定的程序',
  },
}

/** The harness ties its data to one address and protocol, so each pair gets a profile. */
function profile(gateway, protocol) {
  const address = gateway.toLowerCase().replace(/^https?:\/\//, '').replace(/[^a-z0-9]+/g, '-')
  return `kettu-${address.slice(0, 60)}-${protocol}`
}

async function register() {
  const text = async (key) => String((await kettu.call('settings.get', key)) ?? '').trim()
  const [program, gateway, protocol, models] = await Promise.all(
    ['program', 'gateway', 'protocol', 'models'].map(text),
  )
  const say = TEXTS[(await kettu.call('app.locale')).startsWith('zh') ? 'zh' : 'en']
  // While something is missing, Kettu itself says that the plugin needs setup.
  if (!program || !gateway) {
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
  const { available } = await kettu.call('agents.register', {
    id: AGENT,
    name: 'Magpie',
    command: program,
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
function sync() {
  work = work.then(register).catch((error) => console.error(String(error?.message ?? error)))
  return work
}

kettu.on('settings.changed', sync)
sync()
