local M = {}
local config
local limit = 1024 * 1024
local text_limit = 65536
local received_text_limit = 8192
local receive_timeout = 65000
local body_prefix = '│ '
local body_namespace = vim.api.nvim_create_namespace('straps_messenger.body')
local draft_buffers = {}
local registered_tool
local tool_source = "return function(input) return require('straps_messenger').agent_draft(input) end"

local function notify(message)
  vim.notify(message, vim.log.levels.ERROR, { title = 'Messenger' })
end

local function valid_text(text)
  return type(text) == 'string' and #text > 0 and #text <= text_limit and not text:find('\0', 1, true)
end

local function scratch(title, lines, editable)
  local buf = vim.api.nvim_create_buf(false, true)
  vim.api.nvim_buf_set_name(buf, 'messenger://' .. title .. '/' .. buf)
  vim.bo[buf].buftype = 'nofile'
  vim.bo[buf].bufhidden = 'wipe'
  vim.bo[buf].swapfile = false
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, lines)
  vim.bo[buf].modifiable = editable
  vim.cmd('botright split')
  vim.api.nvim_win_set_buf(0, buf)
  return buf
end

local function run(command, input, done, settings, offset, on_timeout)
  settings = settings or config
  if not settings then return notify('Call setup first') end
  local chunks, bytes, failed = {}, 0, false
  local process
  local function output(err, data)
    if err then failed = true end
    if not data then return end
    bytes = bytes + #data
    if bytes > limit then
      failed = true
      if process then process:kill(9) end
      return
    end
    if not failed then chunks[#chunks + 1] = data end
  end
  local errors, error_bytes = {}, 0
  local function stderr(err, data)
    if err then failed = true end
    if not data then return end
    error_bytes = error_bytes + #data
    if error_bytes > limit then
      failed = true
      if process then process:kill(9) end
    else
      errors[#errors + 1] = data
    end
  end
  local argv = { settings.helper, '--state', settings.state, command }
  if offset then argv[#argv + 1] = offset end
  local ok, result = pcall(vim.system, argv, {
    stdin = input,
    timeout = command == 'receive' and receive_timeout or 10000,
    text = true,
    stdout = output,
    stderr = stderr,
  }, function(result)
    vim.schedule(function()
      if result.code == 124 and on_timeout then return on_timeout() end
      if failed then return notify('Helper output exceeded limit or stream failed') end
      if result.code ~= 0 then return notify('Helper failed (' .. result.code .. '): ' .. table.concat(errors)) end
      done(table.concat(chunks))
    end)
  end)
  if ok then process = result else notify('Cannot start helper: ' .. tostring(result)) end
end

local function draft(text, reply_to)
  if not valid_text(text) then return notify('Draft must contain 1–65536 bytes without NUL') end
  if reply_to ~= nil and (type(reply_to) ~= 'string' or reply_to == '' or #reply_to > 1024) then
    return notify('Invalid reply id')
  end
  local buf = scratch('draft', vim.split(text, '\n', { plain = true }), true)
  draft_buffers[buf] = reply_to or false
  vim.api.nvim_create_autocmd('BufWipeout', { buffer = buf, once = true, callback = function() draft_buffers[buf] = nil end })
  return buf
end

local function send_text(text, reply_to)
  if not valid_text(text) then return notify('Message must contain 1–65536 bytes without NUL') end
  scratch('send-review', vim.split(text, '\n', { plain = true }), false)
  local body = { text = text, reply_to = reply_to }
  local settings = config
  vim.ui.select({ 'Cancel', 'Send' }, { prompt = 'Send this full message?\n' .. text }, function(choice)
    if choice ~= 'Send' then return end
    run('send', vim.json.encode(body), function() vim.notify('Message sent', vim.log.levels.INFO) end, settings)
  end)
end

local function valid_id(id)
  return type(id) == 'string' and #id == 32 and id:match('^[0-9a-f]+$') ~= nil
end

local function valid_received_message(message)
  if type(message) ~= 'table' or not valid_id(message.id) or type(message.text) ~= 'string'
    or #message.text > received_text_limit or (message.reply_to ~= nil and not valid_id(message.reply_to)) then
    return false
  end
  for field in pairs(message) do
    if field ~= 'id' and field ~= 'text' and field ~= 'reply_to' then return false end
  end
  return true
end

local function receive(command, offset, settings)
  settings = settings or config
  local function recover()
    notify('Receive timed out. Opening messages saved before the timeout (:MessengerInbox).')
    receive('inbox', nil, settings)
  end
  run(command, '', function(output)
    local ok, messages = pcall(vim.json.decode, output)
    if not ok or not vim.islist(messages) then return notify('Invalid helper message array') end
    local lines, body_rows = {}, {}
    local invalid = false
    for _, message in ipairs(messages) do
      if valid_received_message(message) then
        if #lines > 0 then lines[#lines + 1] = '' end
        lines[#lines + 1] = vim.json.encode({ id = message.id, reply_to = message.reply_to })
        lines[#lines + 1] = ''
        for _, line in ipairs(vim.split(message.text, '\n', { plain = true })) do
          body_rows[#body_rows + 1] = #lines
          lines[#lines + 1] = line
        end
      else
        invalid = true
      end
    end
    if not invalid or #lines > 0 then
      local buf = scratch(command, lines, false)
      vim.wo.wrap = true
      vim.wo.showbreak = body_prefix
      for _, row in ipairs(body_rows) do
        vim.api.nvim_buf_set_extmark(buf, body_namespace, row, 0, {
          virt_text = { { body_prefix, 'Comment' } }, virt_text_pos = 'inline',
        })
      end
    end
    if invalid then notify('Skipped invalid helper messages') end
  end, settings, offset, command == 'receive' and recover or nil)
end

function M.agent_draft(input)
  if not config or not config.agent_drafts then error('Agent drafts are disabled') end
  if type(input) ~= 'table' or not valid_text(input.text) then error('Invalid draft text') end
  local buf = draft(input.text, input.reply_to)
  if not buf then error('Invalid draft') end
  return 'Draft opened for human review. No message was sent.'
end

M.defaults = { helper = 'straps-message-client', state = vim.fn.stdpath('state') .. '/straps-messenger' }

local function absolute(value)
  return type(value) == 'string' and value:sub(1, 1) == '/' and not value:find('\0', 1, true)
end

function M.setup(opts)
  opts = vim.tbl_extend('force', M.defaults, opts or {})
  assert(absolute(opts.helper) or type(opts.helper) == 'string' and opts.helper ~= '' and not opts.helper:find('[/%z]'),
    'helper must be an absolute path or a command name on PATH')
  assert(absolute(opts.state), 'state must be an absolute path')
  assert(opts.agent_drafts == nil or type(opts.agent_drafts) == 'boolean', 'agent_drafts must be boolean')
  vim.fn.mkdir(vim.fn.fnamemodify(opts.state, ':h'), 'p')
  if opts.agent_drafts then
    local registry = require('straps.registry')
    local existing = registry.get('tool.messenger_draft')
    assert(not existing or (registered_tool and existing.identity == registered_tool.identity),
      'tool.messenger_draft already exists; refusing to replace registry permissions')
    if not existing then registered_tool = registry.define({
      name = 'tool.messenger_draft', kind = 'tool',
      doc = 'Open a message draft for a human. Does not send or run a helper.',
      input_schema = { type = 'object', properties = { text = { type = 'string' }, reply_to = { type = 'string' } }, required = { 'text' }, additionalProperties = false },
      source = tool_source,
    }, { scope = 'global' }) end
  end
  config = { helper = opts.helper, state = opts.state, agent_drafts = opts.agent_drafts == true }
  local commands = {
    MessengerDraft = { function(args) draft(args.args ~= '' and args.args or ' ') end, { nargs = '?' } },
    MessengerReply = { function(args) draft(' ', args.args) end, { nargs = 1 } },
    MessengerSend = { function(args)
      if args.range > 0 then
        send_text(table.concat(vim.api.nvim_buf_get_lines(0, args.line1 - 1, args.line2, false), '\n'),
          draft_buffers[vim.api.nvim_get_current_buf()] or nil)
      else
        local buf = vim.api.nvim_get_current_buf()
        if draft_buffers[buf] == nil then return notify('Select lines or open MessengerDraft first') end
        send_text(table.concat(vim.api.nvim_buf_get_lines(buf, 0, -1, false), '\n'), draft_buffers[buf] or nil)
      end
    end, { range = true } },
    MessengerReceive = { function() receive('receive') end, {} },
    MessengerInbox = { function(args)
      if args.args == '' then return receive('inbox') end
      if not args.args:match('^[0-9]+$') then return notify('Inbox offset must be a nonnegative decimal integer') end
      receive('inbox', args.args)
    end, { nargs = '?' } },
    MessengerRetry = { function()
      local settings = config
      vim.ui.select({ 'Cancel', 'Retry' }, { prompt = 'Retry previously approved pending messages?' }, function(choice)
        if choice == 'Retry' then run('retry', '', function() vim.notify('Retry finished', vim.log.levels.INFO) end, settings) end
      end)
    end, {} },
  }
  for name, spec in pairs(commands) do
    spec[2].force = true
    vim.api.nvim_create_user_command(name, spec[1], spec[2])
  end
end

return M
