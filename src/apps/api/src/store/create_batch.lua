-- Each row observes the holds and revisions produced by earlier rows.
-- Business denials are normal results. A runtime error may follow a partial
-- mutation, so stop and leave that row and the suffix for reconciliation.
local count = #KEYS / nk
assert(count == math.floor(count) and #ARGV == count * na)
local out = {}
for i = 1, count do
    local ok, value = pcall(apply, {unpack(KEYS,(i-1)*nk+1,i*nk)},
                                   {unpack(ARGV,(i-1)*na+1,i*na)})
    if not ok or not value then
        for j = i, count do out[j] = false end
        break
    end
    out[i] = value
end
return out
