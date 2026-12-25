local root = vim.fn.fnamemodify(debug.getinfo(1, 'S').source:sub(2), ':p:h:h:h')
vim.opt.rtp:prepend(root)
vim.opt.rtp:prepend(vim.env.STRAPS_ROOT or (root .. '/../straps'))
local count = 0
local function check(value, message)
  count = count + 1
  if count == tonumber(vim.env.MESSENGER_INVERT) then value = not value end
  assert(value, 'assertion ' .. count .. ': ' .. message)
end
local dir = vim.fn.tempname()
vim.fn.mkdir(dir, 'p')
vim.fn.writefile({ '{}' }, dir .. '/state.json')
local child = vim.api.nvim_create_buf(false, true)
local parent = vim.api.nvim_get_current_buf()
vim.b[child].straps_parent = parent
vim.b[child].straps_session, vim.b[parent].straps_session = true, true
local adapter, calls = nil, {}
package.loaded['straps.relay'] = { set = function(value) adapter = value end }
vim.system = function(argv, opts, cb)
  local job = { command = argv[4], body = opts.stdin, wait = function() end }
  function job.finish(data)
    opts.stdout(nil, vim.json.encode(data))
    cb({ code = 0, signal = 0 })
  end
  function job.kill() cb({ code = 0, signal = 9 }) end
  calls[#calls + 1] = job
  return job
end
local function take(command)
  local found
  assert(vim.wait(1000, function()
    for i, job in ipairs(calls) do
      if job.command == command then found = table.remove(calls, i); return true end
    end
  end, 2), command)
  return found
end
local messenger = require('straps_messenger')
messenger.setup({ session_sync = true, state = dir })
take('inbox').finish({})
local sync = take('sync')
local body = vim.json.decode(sync.body)
check(body.mirror and #body.sessions == 2, 'register unnamed parent and child')
check(vim.islist(body.waiting) and #body.waiting == 0, 'mirror sync sends an empty waiting list')
local thread = vim.b[child].straps_messenger_thread_id
check(thread and thread ~= vim.b[parent].straps_messenger_thread_id, 'distinct live addresses')
local answers = {}
local function answer(i, text) answers[#answers + 1] = i or text; return true end
local original = adapter
local spec = { kind = 'permission', text = string.rep('π\\"', 5500), choices = { 'No', 'Yes' } }
local close = adapter.prompt(child, spec, answer)
messenger.setup({ session_sync = true, state = dir, watch = true })
check(original == adapter, 'keep pending questions across watch changes')
check(#calls == 0, 'wait for registration')
local function synced(job, records) job.finish({ status = 'ok', slot = 'sent', deliver = records or {} }) end
synced(sync)
take('retry-mirror').finish({ status = 'sent', pending = 0 })
local function event(expected, queued)
  local data, last, id, valid = {}, nil, nil, true
  repeat
    local job = take('send-mirror')
    local payload = vim.json.decode(job.body)
    local part = vim.json.decode(payload.text:sub(10))
    valid = valid and vim.startswith(payload.text, 'STRAPS/1 ') and #payload.text <= 8192 and part.part == #data + 1
      and payload.thread_id == (expected or thread) and (not id or id == part.id)
    id, last = part.id, part.total
    data[#data + 1] = part.data
    job.finish({ status = queued and 'queued' or 'sent', id = string.rep('a', 32) })
  until #data == last
  check(valid, 'ordered UTF-8 fragments on one thread')
  return vim.json.decode(table.concat(data))
end
local parent_id = vim.b[parent].straps_messenger_thread_id
local info = event()
check(vim.tbl_count(info) == 4 and info.kind == 'subagent' and info.status == 'unknown', 'separate subagent event before permission')
check(info.parent == parent_id and info.text == 'Untitled task', 'direct parent address and title')
local review = event()
check(review.text == spec.text and review.choices[2] == 'Yes', 'full review and choices')
local function reply(data, buf, id)
  return { text = 'STRAPS-ANSWER/1 ' .. vim.json.encode(data), thread_id = vim.b[buf or child].straps_messenger_thread_id,
    id = string.rep('b', 32), reply_to = id or review.request }
end
local chat = 0
require('straps.steering').deliver = function() chat = chat + 1 end
synced(take('sync'), { reply({ index = 1 }, parent), reply({ index = 3 }), reply({ text = 'Yes' }), reply({ index = 2 }),
  reply({ index = 1 }), { text = 'STRAPS-ANSWER/1 {', id = string.rep('c', 32), thread_id = thread, reply_to = review.request },
  { text = 'Yes', id = string.rep('d', 32), thread_id = thread } })
take('wait')
check(#answers == 1 and answers[1] == 2, 'only first matching choice wins')
check(chat == 1, 'only ordinary text enters chat')
close('Yes')
local resolved = event()
check(resolved.kind == 'closed' and resolved.request == review.request, 'close same request')
local dismiss = adapter.prompt(child, { kind = 'question', text = 'Which?', free = true }, answer)
local question = event()
dismiss('dismissed')
check(event().request == question.request, 'local dismissal')
check(adapter.receive(child, reply({ text = 'late' }, child, question.request)) and #answers == 1, 'discard late reply')
adapter.message(child, 'assistant', 'done')
check(event().text == 'done', 'assistant text')
local finish = adapter.prompt(child, { kind = 'question', text = 'Where?', free = true }, answer)
local free = event()
adapter.receive(child, reply({ text = 'here' }, child, free.request))
check(answers[2] == 'here', 'accept free text')
finish('here')
check(event().request == free.request, 'close answered question')
local function status(value)
  vim.b[child].straps_status = value
  vim.api.nvim_exec_autocmds('User', { pattern = 'StrapsStatusChanged', data = { bufnr = child, status = value } })
end
local defer, retry = vim.defer_fn
vim.defer_fn = function(fn, ms)
  if ms == 5000 then retry = fn; return end
  return defer(fn, ms)
end
status('running')
status('running')
check(event(thread, true).status == 'working', 'report run start without chat')
check(vim.wait(1000, function() return retry ~= nil end, 2), 'schedule retry after queued receipt')
vim.defer_fn = defer
vim.api.nvim_buf_delete(parent, { force = true })
status('idle')
adapter.message(child, 'assistant', 'after retry')
check(#calls == 0, 'hold idle status and chat behind queued metadata')
retry()
take('retry-mirror').finish({ status = 'sent', pending = 0 })
local idle = event()
check(idle.status == 'idle' and idle.parent == parent_id and idle.text == info.text, 'retain parent on run end after close')
check(event().text == 'after retry', 'skip duplicate run starts and advance once after retry')
local middle = vim.api.nvim_create_buf(false, true)
local leaf = vim.api.nvim_create_buf(false, true)
vim.b[middle].straps_parent, vim.b[leaf].straps_parent = child, middle
vim.b[middle].straps_session, vim.b[leaf].straps_session = true, true
adapter.message(leaf, 'user', 'nested')
local mid_id, leaf_id = vim.b[middle].straps_messenger_thread_id, vim.b[leaf].straps_messenger_thread_id
local sessions = { { thread_id = thread }, { thread_id = mid_id }, { thread_id = leaf_id } }
adapter.synced(sessions, { leaf, middle, child })
check(event(mid_id).parent == thread, 'announce ancestor before descendant')
check(event(leaf_id).parent == mid_id, 'announce direct parent before child text')
check(event(leaf_id).text == 'nested', 'send nested text after metadata')
vim.b[leaf].straps_status = 'running'
adapter.synced(sessions, { leaf, middle, child })
check(event(leaf_id).status == 'working', 'reconcile missed run change at sync')
messenger.setup({ state = dir })
check(adapter == nil, 'disconnect on disable')
vim.fn.delete(dir, 'rf')
print('MESSENGER_ASSERTIONS=' .. count)
