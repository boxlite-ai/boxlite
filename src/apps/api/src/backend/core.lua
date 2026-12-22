-- The wire passes integer fields as decimal strings to avoid cjson rounding.
local M = 9007199254740991
local function uint(v)
    assert(type(v) == 'string' and string.match(v, '^%d+$'))
    local n = tonumber(v)
    assert(n <= M)
    return n
end
local function decimal(n)
    assert(n >= 0 and n <= M)
    return string.format('%.0f', n)
end
local function read(key)
    local values, map = redis.call('HGETALL', key), {}
    for i = 1, #values, 2 do map[values[i]] = values[i+1] end
    return map
end
local function write(key, fields)
    local values = {}
    for field,value in pairs(fields) do
        values[#values+1] = field
        values[#values+1] = value
    end
    redis.call('HSET', key, unpack(values))
end
local dims = {'cpu_milli', 'mem_mib', 'disk_bytes'}
local function matches(a,b,fields)
    for _,k in ipairs(fields) do
        if not a[k] or a[k] ~= b[k] then return false end
    end
    return true
end
