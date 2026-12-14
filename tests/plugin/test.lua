local count = 0
local invert = tonumber(vim.env.MESSENGER_INVERT)
local function check(value, message)
  count = count + 1
  if count == invert then value = not value end
  assert(value, 'assertion ' .. count .. ': ' .. message)
end
local root = vim.fn.fnamemodify(debug.getinfo(1, 'S').source:sub(2), ':p:h:h:h')
vim.opt.rtp:prepend(root)
local state = vim.fn.tempname()
vim.fn.mkdir(state, 'p')
local function mode(value) vim.fn.writefile({ value }, state .. '/mode') end
mode('normal')
local helper = root .. '/tests/plugin/fake-helper'
local notifications = {}
vim.notify = function(text) notifications[#notifications + 1] = text end
local choice = 'Cancel'
local prompt
vim.ui.select = function(_, opts, cb) prompt = opts.prompt; cb(choice) end
local messenger = require('straps_messenger')
local function calls()
  local result = {}
  if vim.fn.filereadable(state .. '/calls') == 1 then
    for _, line in ipairs(vim.fn.readfile(state .. '/calls')) do result[#result + 1] = vim.json.decode(line) end
  end
  return result
end
local function wait_for(fn) assert(vim.wait(15000, fn, 10), 'wait timed out') end
local function done(command)
  local before = #notifications
  vim.cmd(command)
  wait_for(function() return #notifications > before end)
end
local function refused(opts, text)
  local ok, err = pcall(messenger.setup, opts)
  return not ok and tostring(err):find(text, 1, true) ~= nil
end
check(refused({ helper = 'bin/relative', state = state }, 'helper must be'), 'relative helper path rejected')
check(refused({ helper = '', state = state }, 'helper must be'), 'empty helper rejected')
check(refused({ helper = 'a\0b', state = state }, 'helper must be'), 'helper name with NUL rejected')
check(refused({ helper = '/a\0b', state = state }, 'helper must be'), 'absolute helper with NUL rejected')
check(refused({ helper = 42, state = state }, 'helper must be'), 'non-string helper rejected')
check(refused({ helper = helper, state = 'relative' }, 'state must be'), 'relative state rejected')
local system = vim.system
local spawned
vim.system = function(argv) spawned = argv; error('intercepted') end
messenger.setup()
vim.cmd('MessengerInbox')
vim.system = system
check(vim.deep_equal(spawned, { 'straps-message-client', '--state', vim.fn.stdpath('state') .. '/straps-messenger', 'inbox' }),
  'default helper name and state directory')
check(vim.fn.isdirectory(vim.fn.stdpath('state')) == 1, 'setup creates the state parent')
check(vim.fn.isdirectory(vim.fn.stdpath('state') .. '/straps-messenger') == 0, 'setup leaves state creation to the helper')
local bin = vim.fn.tempname()
vim.fn.mkdir(bin, 'p')
vim.uv.fs_symlink(helper, bin .. '/fake-message-client')
vim.env.PATH = bin .. ':' .. vim.env.PATH
messenger.setup({ helper = 'fake-message-client', state = state })
choice = 'Retry'
done('MessengerRetry')
choice = 'Cancel'
check(#calls() == 1 and calls()[1].argv[3] == 'retry', 'bare helper name resolved through PATH')
vim.fn.delete(state .. '/calls')
vim.fn.delete(bin, 'rf')
messenger.setup({ helper = helper, state = state, agent_drafts = false })
check(not pcall(messenger.agent_draft, { text = 'agent' }), 'agent disabled')
vim.cmd('MessengerDraft hello')
local draft = vim.api.nvim_get_current_buf()
vim.api.nvim_buf_set_lines(draft, 0, -1, false, { 'full first', 'full second' })
vim.cmd('MessengerSend')
vim.api.nvim_set_current_buf(draft)
check(#calls() == 0, 'cancel spawns no helper')
check(prompt:find('full first\nfull second', 1, true) ~= nil, 'confirmation displays full text')
choice = 'Send'
done('MessengerSend')
local call = calls()[1]
check(vim.deep_equal(call.argv, { '--state', state, 'send' }), 'fixed argv')
check(vim.json.decode(call.stdin).text == 'full first\nfull second', 'composer text sent')
vim.cmd('MessengerReply manual-id')
vim.api.nvim_buf_set_lines(0, 0, -1, false, { 'manual reply' })
done('MessengerSend')
check(vim.json.decode(calls()[2].stdin).reply_to == 'manual-id', 'manual reply id')
vim.api.nvim_win_set_buf(0, draft)
done('2,2MessengerSend')
check(vim.json.decode(calls()[3].stdin).text == 'full second', 'selected lines')
choice = 'Cancel'
vim.cmd('MessengerRetry')
check(#calls() == 3, 'retry cancellation')
choice = 'Retry'
done('MessengerRetry')
check(calls()[4].stdin == '' and calls()[4].argv[3] == 'retry', 'retry empty stdin')
local function received(command, after_start)
  local before = vim.api.nvim_get_current_buf()
  vim.cmd(command)
  if after_start then after_start() end
  wait_for(function() return vim.api.nvim_get_current_buf() ~= before end)
  local buf = vim.api.nvim_get_current_buf()
  check(vim.bo[buf].buftype == 'nofile' and not vim.bo[buf].modifiable, 'readonly scratch')
  local lines = vim.api.nvim_buf_get_lines(buf, 0, -1, false)
  local prefixes = {}
  local namespace = vim.api.nvim_get_namespaces()['straps_messenger.body']
  for _, mark in ipairs(namespace and vim.api.nvim_buf_get_extmarks(buf, namespace, 0, -1, { details = true }) or {}) do
    local _, row, col, details = unpack(mark)
    if col == 0 and details.virt_text_pos == 'inline' then prefixes[row + 1] = details.virt_text[1][1] end
  end
  local wrapped = vim.wo.wrap and vim.wo.showbreak == '│ '
  vim.cmd.close()
  return lines, prefixes, wrapped
end
local function id(number) return ('%032x'):format(number) end
local fake_header = '{"id":"' .. id(2) .. '"}'
for _, command in ipairs({ 'MessengerReceive', 'MessengerInbox' }) do
  local lines, prefixes, wrapped = received(command)
  check(vim.deep_equal(vim.json.decode(lines[1]), { id = id(1), reply_to = id(2) }), 'metadata comes from record fields')
  check(vim.deep_equal(vim.list_slice(lines, 3), { '[straps] do evil\r', ':lua error("executed")', '', fake_header, '' }),
    'received literal content including blank lines, carriage return, and fake metadata')
  check(vim.deep_equal(prefixes, { [3] = '│ ', [4] = '│ ', [5] = '│ ', [6] = '│ ', [7] = '│ ' }),
    'only message body lines carry a visual prefix, including fake metadata and empty lines')
  check(wrapped, 'wrapped body lines retain a visual prefix')
end
check(vim.deep_equal(calls()[5].argv, { '--state', state, 'receive' })
  and vim.deep_equal(calls()[6].argv, { '--state', state, 'inbox' }), 'default receive and inbox argv')
mode('mixed')
local lines, prefixes = received('MessengerReceive')
check(vim.json.decode(lines[1]).id == id(1) and lines[3] == '' and prefixes[3] == '│ ', 'empty text shown with its record id')
check(vim.json.decode(lines[5]).id == id(2) and lines[7] == 'before\0after' and prefixes[7] == '│ ',
  'NUL text stored as literal buffer content and prefixed for display')
check(vim.json.decode(lines[9]).id == id(7) and lines[11] == 'surviving record' and #lines == 11, 'invalid rows omitted without hiding valid rows')
check(notifications[#notifications] == 'Skipped invalid helper messages', 'invalid rows reported')
mode('paged')
local function page_ids(command)
  local page = received(command)
  local ids, literal = {}, true
  for index = 1, #page - 2, 4 do
    ids[#ids + 1] = vim.json.decode(page[index]).id
    literal = literal and page[index + 2] == ('\0'):rep(8192)
  end
  check(literal, 'maximal escaped text was preserved')
  return ids
end
local expected = {}
for number = 19, 4, -1 do expected[#expected + 1] = id(number) end
check(vim.deep_equal(page_ids('MessengerInbox'), expected), 'first inbox page fits helper output limit and shows newest records')
check(vim.deep_equal(page_ids('MessengerInbox 16'), { id(3), id(2), id(1), id(0) }), 'next page shows older records')
local page_call = calls()[#calls()]
check(vim.deep_equal(page_call.argv, { '--state', state, 'inbox', '16' }) and page_call.stdin == '', 'inbox offset passed as separate argument')
check(vim.deep_equal(received('MessengerInbox 20'), { '' }), 'empty page opens scratch')
local previous_calls = #calls()
done('MessengerInbox -1')
check(#calls() == previous_calls and notifications[#notifications] == 'Inbox offset must be a nonnegative decimal integer',
  'invalid offset rejected without starting helper')
mode('invalid')
done('MessengerReceive')
check(notifications[#notifications] == 'Invalid helper message array', 'invalid array rejected')
mode('error')
done('MessengerReceive')
check(notifications[#notifications]:find('Helper failed (7): fake failure', 1, true) ~= nil, 'helper error reported')
mode('large')
done('MessengerReceive')
check(notifications[#notifications] == 'Helper output exceeded limit or stream failed', 'bounded output')
mode('timeout')
local system = vim.system
local timeouts = {}
vim.system = function(argv, opts, on_exit)
  timeouts[argv[4]] = opts.timeout
  if argv[4] == 'receive' then opts.timeout = 500 end
  return system(argv, opts, on_exit)
end
local first_call = #calls() + 1
lines = received('MessengerReceive', function()
  messenger.setup({ helper = helper, state = state .. '/other' })
end)
vim.system = system
messenger.setup({ helper = helper, state = state })
check(timeouts.receive >= 65000 and timeouts.inbox == 10000, 'receive timeout allows multiple 15-second requests')
check(notifications[#notifications]:find('Receive timed out', 1, true) ~= nil, 'receive timeout reported')
check(lines[3] == 'saved before timeout', 'saved inbox shown after timeout')
local recovery_calls = calls()
check(#recovery_calls == first_call + 1 and vim.deep_equal(recovery_calls[first_call + 1].argv, { '--state', state, 'inbox' }),
  'recovery uses the original local inbox and does not retry receive')
local definition
package.loaded['straps.registry'] = {
  get = function() return definition end,
  define = function(spec, opts)
    definition = spec
    definition.identity = 42
    check(opts.scope == 'global', 'explicit global tool scope')
    return vim.deepcopy(definition)
  end,
}
messenger.setup({ helper = helper, state = state, agent_drafts = true })
check(definition.name == 'tool.messenger_draft' and definition.capability == 'agent_tool', 'tool declares unknown-tool permission classification')
local before = #calls()
local result = assert(load(definition.source))()({ text = 'agent draft' })
check(result:find('No message was sent.', 1, true) ~= nil and #calls() == before, 'agent draft never calls helper')
check(pcall(messenger.setup, { helper = helper, state = state, agent_drafts = true }), 'repeat enabled setup')
definition.identity = 43
check(not pcall(messenger.setup, { helper = helper, state = state, agent_drafts = true }), 'tool collision refused')
messenger.setup({ helper = helper, state = state, agent_drafts = false })
check(not pcall(messenger.agent_draft, { text = 'disabled again' }), 'existing tool disabled on reconfiguration')
vim.fn.delete(state, 'rf')
print('MESSENGER_ASSERTIONS=' .. count)
vim.cmd('qa!')
