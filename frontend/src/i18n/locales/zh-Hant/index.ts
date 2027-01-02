import accounts from './accounts.json'
import appearance from './appearance.json'
import auth from './auth.json'
import common from './common.json'
import dashboard from './dashboard.json'
import errors from './errors.json'
import groups from './groups.json'
import keys from './keys.json'
import navigation from './navigation.json'
import plugins from './plugins.json'
import proxies from './proxies.json'
import settings from './settings.json'
import systemUpdate from './systemUpdate.json'
import usage from './usage.json'

export { zhHant as uiLocale } from '@codex-proxy/ui/locale'

export default {
  ...accounts,
  ...appearance,
  ...auth,
  ...common,
  ...dashboard,
  ...errors,
  ...groups,
  ...keys,
  ...navigation,
  ...plugins,
  ...proxies,
  ...settings,
  ...systemUpdate,
  ...usage,
}
