-- Atomic refill-and-consume across multiple buckets. Runs on Valkey (and on
-- Redis, which shares the same EVAL/Lua API).
--
-- Invocation: EVAL script n key1 ... keyN
--                  req1 cap1 rate1 now_idx1 ttl1
--                  req2 ...
--                  atomic
-- where atomic = 1 (all-or-nothing) or 0 (force_consume; per-key, can
-- overdraw the bucket). The Rust side owns the enum; this script just
-- branches on the boolean.
--
-- Note: inside the script body, `redis.call` is the Lua-side API name shared
-- by Valkey and Redis — Valkey did not rename it for compatibility reasons,
-- so the script is portable across both as-is.
--
-- Each bucket is stored as a hash with fields:
--   balance:           current ticket count (integer, may be negative for
--                      force-consumed buckets)
--   last_window_index: monotonic integer identifying the most recent aligned
--                      window applied to this bucket; Rust computes this via
--                      `align::window_index(now, interval)`.
--
-- Clock skew across writers: when `now_idx < stored last_window_index` we
-- treat the caller as having a clock behind a peer ("stale"). In that case
-- we still allow the consume to proceed against the existing balance (which
-- a faster peer has already refilled), but we do NOT refill again and we do
-- NOT overwrite `last_window_index` — preserving monotonicity protects
-- against a later fast-clock call double-counting the same window. The
-- stale event is reported back per-key so the Rust side can log it.
--
-- Returns: an array of strings; one entry per key, formatted as
-- "<success>:<remaining>:<stale>" where success is 1 or 0, remaining is
-- max(0, balance_after), and stale is 1 if the caller's now_idx was strictly
-- below the stored last_window_index (else 0).

local n = #KEYS
local atomic = tonumber(ARGV[n * 5 + 1]) == 1

-- Phase 1: read state, apply refill in memory only.
local states = {}
for i = 1, n do
  local key = KEYS[i]
  local base = (i - 1) * 5
  local requested    = tonumber(ARGV[base + 1])
  local capacity     = tonumber(ARGV[base + 2])
  local refill_rate  = tonumber(ARGV[base + 3])
  local now_idx      = tonumber(ARGV[base + 4])
  local ttl          = tonumber(ARGV[base + 5])

  local data = redis.call("HMGET", key, "balance", "last_window_index")
  local balance
  local stale = 0
  if data[1] == false then
    -- Brand-new bucket: start full.
    balance = capacity
  else
    balance = tonumber(data[1])
    local last_idx = tonumber(data[2])
    if now_idx < last_idx then
      -- Stale-clock writer: this gateway's clock is behind whoever wrote
      -- last_idx. Skip refill and keep the stored index so we don't let a
      -- later monotonic-forward call double-refill the same window.
      stale = 1
    else
      local intervals_elapsed = now_idx - last_idx
      if intervals_elapsed > 0 then
        balance = balance + intervals_elapsed * refill_rate
        if balance > capacity then balance = capacity end
      end
    end
  end

  states[i] = {
    key = key,
    requested = requested,
    refilled_balance = balance,
    now_idx = now_idx,
    ttl = ttl,
    stale = stale,
  }
end

-- Phase 2: for atomic consume, check that every request fits.
-- Special case: `requested == 0` means "verify balance is strictly positive
-- but don't debit" — used for `tokens_per_X` pre-checks, where the actual
-- usage is consumed post-request via `force_consume`.
local all_ok = true
if atomic then
  for i = 1, n do
    local s = states[i]
    if s.requested == 0 then
      if s.refilled_balance <= 0 then
        all_ok = false
        break
      end
    else
      if s.refilled_balance < s.requested then
        all_ok = false
        break
      end
    end
  end
end

-- Phase 3: persist new state and build per-key result.
local results = {}
for i = 1, n do
  local s = states[i]
  local new_balance
  local success

  if atomic then
    if all_ok then
      -- requested == 0 keeps the balance unchanged (just a check).
      new_balance = s.refilled_balance - s.requested
      success = 1
    else
      -- Atomic rejection is all-or-nothing: every receipt reports
      -- success = 0 even when this particular bucket had enough balance,
      -- because no debit happened anywhere. Still persist the refill so
      -- the next call doesn't double-refill.
      new_balance = s.refilled_balance
      success = 0
    end
  else
    -- force_consume: always debit, allow negative balance.
    new_balance = s.refilled_balance - s.requested
    success = 1
  end

  if s.stale == 1 then
    -- Don't advance last_window_index for a stale writer; only update the
    -- balance to reflect this consume's debit. EXPIRE still fires so an
    -- active-but-stale bucket isn't garbage-collected.
    redis.call("HSET", s.key, "balance", tostring(new_balance))
  else
    redis.call("HMSET", s.key,
      "balance", tostring(new_balance),
      "last_window_index", tostring(s.now_idx))
  end
  redis.call("EXPIRE", s.key, s.ttl)

  local remaining
  if new_balance < 0 then remaining = 0 else remaining = new_balance end
  results[i] = tostring(success) .. ":" .. tostring(remaining) .. ":" .. tostring(s.stale)
end

return results
