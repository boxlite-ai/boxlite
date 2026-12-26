-- Nonnegative scores are reconciliation deadlines. Keep the size of
-- each nonempty receipt index in the same ZSET, outside the due range.
-- This is evidence for repair, never an additional admission limit.
local function index_receipts(checks, receipts)
    local count = redis.call('hlen',receipts)
    if count == 0 then
        redis.call('zrem',checks,receipts)
    else
        redis.call('zadd',checks,-count,receipts)
    end
end

-- A restored zero can agree with a lost hash while a Runner still has
-- work or a stopped Box still owns its grant.
local function receipts_match(holds, owners, pending, queue, checks, held, used)
    if held ~= redis.call('hlen',holds) or used ~= redis.call('hlen',owners)
        or used ~= -tonumber(redis.call('zscore',checks,owners) or '0') then
        return false
    end
    local count = redis.call('hlen',pending)
    if count < held or count ~= -tonumber(redis.call('zscore',checks,pending) or '0') then
        return false
    end
    local waiting = count - held
    return waiting <= 0 or waiting <= (tonumber(redis.call('hget',queue,'queued_count')) or 0)
end
