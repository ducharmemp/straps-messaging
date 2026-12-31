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
local notifications, levels = {}, {}
vim.notify = function(text, level)
  notifications[#notifications + 1] = text
  levels[#notifications] = level
end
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
check(refused({ helper = helper, state = state, watch = 'yes' }, 'watch must be boolean'), 'non-boolean watch rejected')
local system = vim.system
local spawned
vim.system = function(argv) spawned = argv; error('intercepted') end
messenger.setup()
vim.cmd('MessengerInbox')
vim.system = system
messenger.setup({ helper = '/nonexistent/helper', state = state })
vim.cmd('MessengerInbox')
check(vim.startswith(notifications[#notifications], 'straps-messenger: Cannot start helper: ENOENT'), 'a missing helper is reported without a source location')
check(vim.deep_equal(spawned, { 'straps-message-client', '--state', vim.fn.stdpath('state') .. '/straps-messenger', 'inbox' }),
  'default helper name and state directory')
check(vim.fn.isdirectory(vim.fn.stdpath('state')) == 1, 'setup creates the state parent')
check(vim.fn.isdirectory(vim.fn.stdpath('state') .. '/straps-messenger') == 0, 'setup leaves state creation to the helper')
for _, name in ipairs({ 'Draft', 'Inbox', 'Receive', 'Reply', 'Retry', 'Send', 'Watch' }) do
  local command = vim.api.nvim_get_commands({})['Messenger' .. name]
  check(vim.startswith(command.desc or command.definition, 'straps-messenger: '), 'Messenger' .. name .. ' has a description')
end
local bin = vim.fn.tempname()
vim.fn.mkdir(bin, 'p')
vim.uv.fs_symlink(helper, bin .. '/fake-message-client')
vim.env.PATH = bin .. ':' .. vim.env.PATH
messenger.setup({ helper = 'fake-message-client', state = state })
done('MessengerRetry')
check(#calls() == 1 and calls()[1].argv[3] == 'retry', 'bare helper name resolved through PATH')
vim.fn.delete(state .. '/calls')
vim.fn.delete(bin, 'rf')
messenger.setup({ helper = helper, state = state })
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
check(vim.deep_equal(vim.json.decode(call.stdin), { { type = 'note', body = { text = 'full first\nfull second' } } }),
  'the draft is sent as one note record, without an id, a time or a thread')
check(notifications[#notifications] == 'straps-messenger: Message sent' and levels[#notifications] == vim.log.levels.INFO,
  'a sent receipt reports the message as sent')
local reply_target = ('%032x'):format(4097)
vim.cmd('MessengerReply ' .. reply_target)
vim.api.nvim_buf_set_lines(0, 0, -1, false, { 'manual reply' })
done('MessengerSend')
check(vim.deep_equal(vim.json.decode(calls()[2].stdin), { { type = 'note', body = { text = 'manual reply', reply = reply_target } } }),
  'a reply draft sends a note whose body names the reply target')
vim.api.nvim_win_set_buf(0, draft)
done('2,2MessengerSend')
check(vim.json.decode(calls()[3].stdin)[1].body.text == 'full second', 'selected lines')
prompt, choice = nil, 'Cancel'
done('MessengerRetry')
check(prompt == nil, 'MessengerRetry asks for no confirmation')
check(calls()[4].stdin == '' and calls()[4].argv[3] == 'retry', 'retry empty stdin')
check(notifications[#notifications] == 'straps-messenger: Retry finished', 'a finished retry is reported')
choice = 'Send'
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
  check(vim.deep_equal(vim.json.decode(lines[1]), { id = id(1), type = 'note.reply', reply = id(2) }), 'metadata comes from record members')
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
check(vim.json.decode(lines[9]).id == id(5) and lines[11] == 'unknown members', 'a record with members the extension does not know is shown')
check(vim.json.decode(lines[13]).id == id(7) and lines[15] == 'surviving record' and #lines == 15, 'invalid rows omitted without hiding valid rows')
check(notifications[#notifications] == 'straps-messenger: Skipped invalid helper messages', 'invalid rows reported')
mode('types')
local before_types = #notifications
lines = received('MessengerInbox')
check(vim.deep_equal(vim.json.decode(lines[1]), { id = id(3), type = 'session.send', thread = ('c'):rep(32), reply = id(4099) })
  and lines[3] == 'to a session' and #lines == 3, 'only note.reply and session.send records are shown, with their thread')
check(#notifications == before_types, 'a record of an unknown type and a session.answer are left out without a notice')
local function send_draft(text)
  vim.cmd('MessengerDraft ' .. text)
  done('MessengerSend')
  vim.cmd.close()
  vim.cmd.close()
end
mode('queued')
send_draft('undelivered')
check(notifications[#notifications] == 'straps-messenger: Message queued, because the relay did not accept it (relay returned 503).'
  .. ' :MessengerRetry submits it now. Otherwise the helper submits it with the next send or sync after the queue backoff,'
  .. ' which lasts 5 seconds after each failed submission. A sync runs only when inbound_sessions is on.'
  and levels[#notifications] == vim.log.levels.WARN, 'a queued receipt warns with the relay error and names what submits the message')
mode('receipt')
send_draft('unreadable receipt')
check(notifications[#notifications] == 'straps-messenger: Invalid send receipt', 'a receipt with an unknown status is reported')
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
check(#calls() == previous_calls and notifications[#notifications] == 'straps-messenger: Inbox offset must be a nonnegative decimal integer',
  'invalid offset rejected without starting helper')
mode('invalid')
done('MessengerReceive')
check(notifications[#notifications] == 'straps-messenger: Invalid helper message array', 'invalid array rejected')
mode('error')
done('MessengerReceive')
check(notifications[#notifications]:find('Helper failed (7): fake failure', 1, true) ~= nil, 'helper error reported')
mode('large')
done('MessengerReceive')
check(notifications[#notifications] == 'straps-messenger: Helper output exceeded limit or stream failed', 'bounded output')
mode('timeout')
local system = vim.system
local timeouts = {}
vim.system = function(argv, opts, on_exit)
  timeouts[argv[4]] = opts.timeout
  if argv[4] == 'receive' then opts.timeout = 3000 end
  return system(argv, opts, on_exit)
end
local first_call = #calls() + 1
lines = received('MessengerReceive', function()
  messenger.setup({ helper = helper, state = state .. '/other' })
end)
vim.system = system
messenger.setup({ helper = helper, state = state })
check(timeouts.receive == 65000 and timeouts.inbox == 65000, 'receive and inbox use the helper timeout')
check(notifications[#notifications]:find('Receive timed out', 1, true) ~= nil, 'receive timeout reported')
check(lines[3] == 'saved before timeout', 'saved inbox shown after timeout')
local recovery_calls = calls()
check(#recovery_calls == first_call + 1 and vim.deep_equal(recovery_calls[first_call + 1].argv, { '--state', state, 'inbox' }),
  'recovery uses the original local inbox and does not retry receive')
mode('normal')
vim.fn.delete(state .. '/calls')
local function commands()
  local result = {}
  for _, entry in ipairs(calls()) do result[#result + 1] = entry.argv[3] end
  return result
end
local function pids_of(name)
  local result = {}
  for _, entry in ipairs(calls()) do if entry.argv[3] == name then result[#result + 1] = entry.pid end end
  return result
end
local function calls_of(name) return #pids_of(name) end
local function alive(pid) return vim.uv.kill(pid, 0) == 0 end
local function unwatch()
  messenger.setup({ helper = helper, state = state, watch = false })
  for _, name in ipairs({ 'wait', 'receive', 'inbox' }) do vim.fn.delete(state .. '/' .. name .. '-sequence') end
  vim.fn.delete(state .. '/release')
  vim.wait(100)
  vim.fn.delete(state .. '/calls')
end
system = vim.system
timeouts = {}
vim.system = function(argv, opts, on_exit)
  timeouts[argv[4]] = opts.timeout
  return system(argv, opts, on_exit)
end
vim.cmd('MessengerDraft x')
choice = 'Send'
done('MessengerSend')
done('MessengerRetry')
choice = 'Cancel'
messenger.setup({ helper = helper, state = state, watch = true })
wait_for(function() return calls_of('wait') == 1 end)
unwatch()
vim.system = system
check(timeouts.send == 65000 and timeouts.retry == 65000 and timeouts.wait == 65000, 'send, retry and wait timeouts allow a held state lock')
messenger._timing.retry_ms, messenger._timing.fast_ms = 50, 1000
local function sequence(name, entries) vim.fn.writefile({ table.concat(entries, ',') }, state .. '/' .. name .. '-sequence') end
local first_note
local function watching(waits, receives, inboxes)
  sequence('wait', waits)
  sequence('receive', receives or {})
  sequence('inbox', inboxes or { 'one' })
  vim.fn.delete(state .. '/calls')
  first_note = #notifications + 1
  messenger.setup({ helper = helper, state = state, watch = true })
end
local function since() return vim.list_slice(notifications, first_note) end
local function arrivals()
  local result = {}
  for _, text in ipairs(since()) do if text:find('new messages?%.') then result[#result + 1] = text end end
  return result
end
local function report()
  done('MessengerWatch')
  return notifications[#notifications]
end
local windows = #vim.api.nvim_list_wins()
watching({ 'ready' }, { 'page' })
wait_for(function() return calls_of('wait') == 2 end)
check(vim.deep_equal(vim.list_slice(commands(), 1, 4), { 'inbox', 'wait', 'receive', 'wait' }), 'watch runs inbox, wait, receive, then waits again')
check(#since() == 1 and since()[1] == 'straps-messenger: 2 new messages. Run :MessengerInbox' and levels[first_note] == vim.log.levels.INFO,
  'one INFO notification counts messages newer than the newest seen')
check(#vim.api.nvim_list_wins() == windows, 'watch opens no window')
unwatch()
watching({ 'ready', 'ready' }, { 'page', 'page' })
wait_for(function() return calls_of('wait') == 3 end)
check(#arrivals() == 1, 'an unchanged page after a second ready is not reported again')
unwatch()
watching({ 'ready' }, { 'empty' })
wait_for(function() return calls_of('wait') == 2 end)
check(#arrivals() == 0, 'an empty page after a ready reports no messages')
unwatch()
messenger._timing.retry_ms = 2000
watching({ 'ready', 'ready' }, { 'page', 'page' })
wait_for(function() return calls_of('receive') == 2 end)
vim.wait(300)
local throttled = calls_of('wait') == 2
wait_for(function() return calls_of('wait') == 3 end)
check(throttled, 'a ready wait whose receive takes nothing waits retry_ms before the next wait')
unwatch()
messenger._timing.retry_ms = 50
watching({ 'fast', 'fast', 'ready', 'fast' }, { 'page' })
wait_for(function() return calls_of('wait') == 5 end)
check(report() == 'straps-messenger: Watch running' and #arrivals() == 1, 'a ready wait resets the fast empty count')
unwatch()
watching({ 'ready' }, { 'held-page' })
wait_for(function() return calls_of('receive') == 1 end)
sequence('inbox', { 'one' })
sequence('wait', {})
messenger.setup({ helper = helper, state = state, watch = true })
wait_for(function() return calls_of('wait') == 2 end)
vim.fn.writefile({}, state .. '/release')
vim.wait(500)
check(calls_of('wait') == 2 and #arrivals() == 0, 'a receive from a previous watch starts no wait and reports nothing')
unwatch()
local function retrying() return vim.tbl_contains(vim.tbl_map(function(text) return text:find('Watch retrying', 1, true) ~= nil end, since()), true) end
watching({ 'error', 'error', 'ready', 'error' }, { 'page' })
wait_for(function() return calls_of('wait') == 5 end)
check(not retrying(), 'a successful receive resets the error count')
unwatch()
watching({ 'error' }, {}, { 'error', 'error', 'one' })
wait_for(function() return calls_of('wait') == 2 end)
check(not retrying(), 'a successful inbox resets the error count')
unwatch()
watching({}, {}, { 'error', 'error', 'block' })
wait_for(function() return calls_of('inbox') == 3 end)
sequence('inbox', { 'error', 'one' })
sequence('wait', {})
messenger.setup({ helper = helper, state = state, watch = true })
wait_for(function() return calls_of('wait') == 1 end)
check(not retrying(), 'setup resets the error count')
unwatch()
messenger._timing.retry_ms = 600
watching({ 'fast' })
wait_for(function() return calls_of('wait') == 1 end)
vim.wait(200)
sequence('inbox', { 'one' })
sequence('wait', {})
messenger.setup({ helper = helper, state = state, watch = true })
wait_for(function() return calls_of('wait') == 2 end)
vim.wait(800)
check(calls_of('wait') == 2, 'a retry scheduled by a previous watch starts nothing')
unwatch()
watching({ 'ready' }, { 'page' })
wait_for(function() return calls_of('receive') == 1 end)
vim.wait(300)
check(calls_of('wait') == 2, 'watch waits again at once after reporting an arrival')
unwatch()
watching({ 'ready' }, { 'empty' })
wait_for(function() return calls_of('wait') == 1 end)
vim.wait(300)
check(calls_of('receive') == 1, 'a ready wait starts receive at once')
unwatch()
watching({ 'slow' })
wait_for(function() return calls_of('wait') == 1 end)
vim.wait(1950)
check(calls_of('wait') == 2, 'a slow empty wait starts the next wait at once')
unwatch()
watching({}, {}, { 'error', 'one' })
wait_for(function() return calls_of('inbox') == 1 end)
vim.wait(300)
check(calls_of('inbox') == 1, 'an error waits retry_ms before the retry')
unwatch()
messenger._timing.retry_ms = 50
watching({}, {}, { 'block' })
wait_for(function() return calls_of('inbox') == 1 end)
local inbox_pid = pids_of('inbox')[1]
unwatch()
vim.wait(200)
check(not alive(inbox_pid), 'setup kills a running watch inbox')
local function held(inboxes, receives, action)
  watching({ 'hold' }, receives, inboxes)
  wait_for(function() return calls_of('wait') == 1 end)
  action()
  vim.fn.writefile({}, state .. '/release')
  wait_for(function() return calls_of('wait') == 2 end)
  local result = arrivals()
  unwatch()
  return result
end
check(#held({ 'one', 'page' }, { 'page' }, function() received('MessengerInbox') end) == 0, 'first inbox page marks messages seen')
check(#held({ 'one', 'page' }, { 'page' }, function() received('MessengerInbox 0') end) == 0, 'inbox offset 0 marks messages seen')
check(#held({ 'one', 'page' }, { 'page' }, function() received('MessengerInbox 00') end) == 0, 'inbox offset 00 marks messages seen')
local older = held({ 'one', 'page' }, { 'page' }, function() received('MessengerInbox 16') end)
check(#older == 1 and older[1]:find('2 new', 1, true), 'a later inbox page leaves the newest seen message unchanged')
check(#held({ 'one' }, { 'page', 'page' }, function() received('MessengerReceive') end) == 0, 'MessengerReceive marks messages seen')
check(#held({ 'one' }, { 'invalid-head', 'invalid-head' }, function() received('MessengerReceive') end) == 0,
  'the raw page head counts as seen before invalid records are filtered')
local function unseen(receive, inboxes)
  watching({ 'ready' }, { receive }, inboxes or { 'empty' })
  wait_for(function() return calls_of('wait') == 2 end)
  local result = arrivals()
  unwatch()
  return result
end
local full = unseen('sixteen')
check(#full == 1 and full[1]:find('16+ new', 1, true), 'a full page with no newest seen message reports 16+')
local five = unseen('five')
check(#five == 1 and five[1]:find('5 new', 1, true), 'a short page with no newest seen message reports its length')
local fifteen = unseen('fifteen')
check(#fifteen == 1 and fifteen[1]:find('15 new', 1, true), 'a page one short of full with no newest seen message reports its length')
local overflow = unseen('sixteen', { 'one' })
check(#overflow == 1 and overflow[1]:find('16+ new', 1, true), 'a full page that no longer holds the newest seen message reports 16+')
local gone = unseen('five', { 'fifteen' })
check(#gone == 1 and gone[1]:find('5 new', 1, true), 'a short page that no longer holds the newest seen message reports its length')
local mixed = unseen('number-first', { 'one' })
check(#mixed == 1 and mixed[1]:find('2 new', 1, true), 'a page element that is not a record counts as new without stopping watch')
local three = unseen('page')
check(#three == 1 and three[1]:find('3 new', 1, true), 'an empty first inbox counts every received message')
watching({}, {}, { 'error', 'one' })
wait_for(function() return calls_of('wait') == 1 end)
check(vim.deep_equal(vim.list_slice(commands(), 1, 3), { 'inbox', 'inbox', 'wait' }), 'inbox failure is retried before any wait')
unwatch()
watching({}, {}, { 'garbage', 'one' })
wait_for(function() return calls_of('wait') == 1 end)
check(vim.deep_equal(vim.list_slice(commands(), 1, 3), { 'inbox', 'inbox', 'wait' }), 'an inbox result that is not a list is retried before any wait')
unwatch()
watching({ 'ready' }, { 'garbage', 'garbage', 'garbage' })
wait_for(function() return #since() == 1 end)
check(since()[1] == 'straps-messenger: Watch retrying after errors: Invalid helper message array', 'a receive result that is not a list counts as an error')
check(calls_of('wait') == 1 and calls_of('receive') == 3, 'a receive result that is not a list retries receive')
unwatch()
watching({ 'ready', 'block' }, { 'error', 'one' }, { 'empty' })
wait_for(function() return #arrivals() == 1 and calls_of('wait') == 2 end)
check(arrivals()[1] == 'straps-messenger: 1 new message. Run :MessengerInbox' and vim.deep_equal(vim.list_slice(commands(), 1, 5), { 'inbox', 'wait', 'receive', 'receive', 'wait' }),
  'a failed receive is retried before the next wait, so messages it saved are announced')
unwatch()
watching({ 'fast', 'fast', 'fast' })
wait_for(function() return #since() == 1 end)
vim.wait(500)
check(calls_of('wait') == 3 and #since() == 1, 'three fast empty waits stop watch with one notification')
check(report() == 'straps-messenger: Watch stopped (relay or helper does not support waiting)', 'MessengerWatch reports the unsupported stop')
unwatch()
watching({ 'fast', 'fast', 'slow', 'fast', 'fast' })
wait_for(function() return calls_of('wait') == 6 end)
check(#since() == 0, 'a slow empty resets the fast empty count')
check(report() == 'straps-messenger: Watch running', 'MessengerWatch reports a running watch')
unwatch()
watching({ 'unknown' })
wait_for(function() return #since() == 1 end)
vim.wait(500)
check(calls_of('wait') == 1 and since()[1] == 'straps-messenger: Watch stopped (helper ' .. helper .. ' does not support waiting)',
  'an old helper stops watch after one wait with a notification naming the helper')
check(report() == 'straps-messenger: Watch stopped (relay or helper does not support waiting)', 'MessengerWatch reports the old helper stop')
unwatch()
check(report() == 'straps-messenger: Watch off', 'MessengerWatch reports watch off after setup without watch')
watching({ 'fast', 'fast', 'error', 'fast', 'fast' })
wait_for(function() return calls_of('wait') == 6 end)
check(#since() == 0 and report() == 'straps-messenger: Watch running', 'an error resets the fast empty count')
unwatch()
messenger._timing.backoff_ms = 10000
watching({ 'error', 'error', 'fast', 'error' })
wait_for(function() return #since() == 1 end)
check(calls_of('wait') == 4 and since()[1]:find('Watch retrying after errors', 1, true), 'a fast empty wait keeps the error count')
unwatch()
watching({ 'garbage', 'garbage', 'garbage' })
wait_for(function() return #since() == 1 end)
vim.wait(500)
check(calls_of('wait') == 3 and since()[1]:find('Watch retrying after errors: Invalid wait result', 1, true),
  'a wait result with an unknown status counts as an error')
unwatch()
watching({ 'scalar', 'scalar', 'scalar' })
wait_for(function() return #since() == 1 end)
vim.wait(500)
check(calls_of('wait') == 3 and since()[1]:find('Watch retrying after errors: Invalid wait result', 1, true),
  'a wait result that is not an object counts as an error')
unwatch()
messenger._timing.backoff_ms = 50
watching({ 'error', 'error', 'error', 'error', 'slow' })
wait_for(function() return calls_of('wait') == 6 end)
check(#since() == 1 and report() == 'straps-messenger: Watch running', 'the retrying notice fires once and a slow empty returns watch to running')
unwatch()
messenger._timing.backoff_ms = 10000
watching({ 'error', 'error', 'error' })
wait_for(function() return #since() == 1 end)
vim.wait(500)
check(calls_of('wait') == 3 and #since() == 1 and since()[1]:find('Watch retrying after errors', 1, true),
  'the third consecutive error notifies once and backs off')
check(report() == 'straps-messenger: Watch retrying after errors', 'MessengerWatch reports the retrying state')
unwatch()
watching({ 'ready' }, { 'error', 'error', 'error', 'error', 'error', 'error' })
wait_for(function() return #since() == 1 end)
vim.wait(500)
check(calls_of('wait') == 1 and calls_of('receive') == 3 and #since() == 1, 'a stuck head that fails every receive backs off')
unwatch()
watching({ 'fast', 'fast' })
wait_for(function() return calls_of('wait') == 3 end)
local stale = pids_of('wait')[3]
sequence('wait', { 'fast' })
sequence('inbox', { 'one' })
messenger.setup({ helper = helper, state = state, watch = true })
wait_for(function() return calls_of('wait') == 5 end)
wait_for(function() return not alive(stale) end)
check(#since() == 0 and alive(pids_of('wait')[5]) and report() == 'straps-messenger: Watch running', 'setup restarts watch with one live wait and reset counts')
check(#vim.api.nvim_get_autocmds({ event = 'VimLeavePre', group = 'straps_messenger.watch' }) == 1, 'repeated setup keeps one exit handler')
vim.api.nvim_exec_autocmds('VimLeavePre', {})
local live = pids_of('wait')[5]
check(vim.wait(5000, function() return not alive(live) end, 10), 'leaving Neovim kills the running wait')
unwatch()
watching({ 'ready' }, {})
wait_for(function() return calls_of('receive') == 1 end)
local receiving = pids_of('receive')[1]
messenger.setup({ helper = helper, state = state, watch = false })
vim.wait(200)
check(alive(receiving), 'setup leaves a running watch receive alive')
vim.uv.kill(receiving, 9)
unwatch()
sequence('inbox', { 'page', 'one' })
sequence('wait', { 'hold' })
sequence('receive', { 'page' })
first_note = #notifications + 1
local stashed
vim.system = function(argv, opts, on_exit)
  return system(argv, opts, function(result) stashed = function() on_exit(result) end end)
end
vim.cmd('MessengerInbox')
wait_for(function() return stashed end)
vim.system = system
messenger.setup({ helper = helper, state = state, watch = true })
wait_for(function() return calls_of('wait') == 1 end)
local before_late = vim.api.nvim_get_current_buf()
stashed()
wait_for(function() return vim.api.nvim_get_current_buf() ~= before_late end)
vim.cmd.close()
vim.fn.writefile({}, state .. '/release')
wait_for(function() return calls_of('wait') == 2 end)
check(#arrivals() == 1 and arrivals()[1]:find('2 new', 1, true), 'an inbox result from a previous setup leaves the newest seen message unchanged')
unwatch()
mode('timeout')
local killed
vim.system = function(argv, opts, on_exit)
  killed = system(argv, opts, on_exit)
  return killed
end
local before_kill = #notifications
vim.cmd('MessengerReceive')
vim.system = system
wait_for(function() return calls_of('receive') == 1 end)
killed:kill(9)
wait_for(function() return #notifications > before_kill end)
check(notifications[#notifications] == 'straps-messenger: Helper stopped by signal 9', 'a killed helper reports its signal')
mode('normal')
choice = 'Send'
vim.cmd('MessengerReply manual-id')
vim.api.nvim_buf_set_lines(0, 0, -1, false, { 'reply to no record' })
done('MessengerSend')
check(notifications[#notifications] == 'straps-messenger: Helper failed (2): straps-message-client: record 1 of type note breaks the record rules',
  'a reply target that is not 32 hexadecimal characters is refused by the helper with status 2')
do
  local hex32, other = ('ab'):rep(16), ('cd'):rep(16)
  local function ids(count)
    local list = {}
    for n = 1, count do list[n] = ('%032x'):format(n) end
    return list
  end
  local function sessions(count)
    local list = {}
    for n, thread in ipairs(ids(count)) do list[n] = { thread = thread, title = 't', status = 'idle', as_of = n } end
    return list
  end
  local function raw(stdin)
    local result = system({ helper, '--state', state, 'sync' }, { stdin = stdin, text = true }):wait()
    return result.code, result.stdout
  end
  local function sync(change)
    local input = { instance = hex32, pid = 1, sessions = { { thread = hex32, title = 't', status = 'idle', as_of = 1, open = { other } } },
      waiting = { other }, cwd = '/tmp', sections = { org = { n = 1 } } }
    if change then change(input, input.sessions[1]) end
    return raw(vim.json.encode(input))
  end
  local function refused(change) return sync(change) == 1 end
  check(sync() == 0, 'the fake helper accepts a sync input with every member')
  check(refused(function(input) input.extra = 1 end) and refused(function(input) input.sessions = nil end)
    and refused(function(_, session) session.extra = 1 end) and refused(function(_, session) session.status = nil end)
    and raw('{"instance":"' .. hex32 .. '","pid":1,"pid":1,"sessions":[]}') == 1 and raw('[]') == 1 and raw('{') == 1,
    'the fake helper refuses a sync input with an unknown, a missing or a repeated member name, and input that is not a JSON object')
  check(refused(function(input) input.instance = 'short' end) and refused(function(input) input.pid = 0 end)
    and refused(function(input) input.pid = '1' end) and refused(function(input) input.pid = 1.5 end)
    and refused(function(input) input.mirror = 'yes' end) and refused(function(input) input.leave = 1 end)
    and refused(function(input) input.cwd = 5 end) and refused(function(input) input.sessions = 'none' end)
    and refused(function(input) input.waiting = { 'short' } end) and refused(function(input) input.waiting = ids(65) end),
    'the fake helper refuses a sync input whose instance, pid, mirror, leave, cwd, sessions or waiting has the wrong type or form')
  check(refused(function(_, session) session.thread = 'short' end) and refused(function(_, session) session.title = 5 end)
    and refused(function(_, session) session.status = 'busy' end) and refused(function(_, session) session.as_of = 1.5 end)
    and refused(function(_, session) session.as_of = -1 end) and refused(function(_, session) session.parent = hex32 end)
    and refused(function(_, session) session.parent = 'short' end) and not refused(function(_, session) session.parent = other end)
    and refused(function(input) input.sessions[2] = vim.deepcopy(input.sessions[1]) end),
    'the fake helper refuses a session whose thread, title, status, as_of or parent breaks the rules, and a repeated thread')
  check(refused(function(_, session) session.open = ids(17) end) and not refused(function(_, session) session.open = ids(16) end)
    and refused(function(_, session) session.open = { other, other } end) and refused(function(_, session) session.open = { 'short' } end)
    and refused(function(_, session) session.open = other end),
    'the fake helper refuses an open list with more than 16 IDs, a repeated ID or an ID that is not 32 hexadecimal characters')
  check(refused(function(input) input.sessions = sessions(65) end) and not refused(function(input) input.sessions = sessions(64) end)
    and not refused(function(input) input.sessions, input.mirror = sessions(65), true end),
    'the fake helper refuses more than 64 sessions unless mirror is set')
  check(refused(function(input) input.leave = true end)
    and not refused(function(input) input.leave, input.sessions, input.waiting = true, {}, nil end),
    'the fake helper refuses leave with sessions or waiting IDs')
  local code, output = sync(function(input) input.sections = { org = { n = 1 }, flat = { 1 }, text = 'x', wide = { t = ('x'):rep(2041) } } end)
  local errors = code == 0 and vim.json.decode(output).section_errors or {}
  table.sort(errors, function(a, b) return a.name < b.name end)
  check(vim.deep_equal(errors, { { name = 'flat', error = 'body is not an object' }, { name = 'text', error = 'body is not an object' },
    { name = 'wide', error = 'body exceeds 2048 bytes' } }),
    'the fake helper exits 0 and names in section_errors a section that is not an object or passes 2,048 bytes')
  check(refused(function(input) input.sections = 'none' end) and refused(function(input) input.sections = { Bad = {} } end)
    and refused(function(input) input.sections = { sessions = { n = 1 } } end) and refused(function(input) input.sections = { machine = { n = 1 } } end)
    and refused(function(input)
      input.sections = {}
      for n = 1, 17 do input.sections['n' .. n] = { n = n } end
    end) and not refused(function(input) input.sections = {} end),
    'the fake helper refuses sections that are not an object, a section name that breaks the rule or is reserved, and more than 16 names')
end
vim.fn.delete(state, 'rf')
print('MESSENGER_ASSERTIONS=' .. count)
vim.cmd('qa!')
