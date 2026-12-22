local key,index=unpack(KEYS,1,2)
local l=read(key)
local batch=cjson.decode(ARGV[1])
if not matches(l,batch,{'runner_id','host_epoch','ledger_epoch','stream_epoch'}) then return 'unknown' end
local through,cut=uint(l.applied_through),uint(l.sampled_through)
local count=uint(l.uncovered_count or '0')
if cut>through or (not l.uncovered_count and cut<through)
    or redis.call('HLEN',index)~=count then return 'unknown' end

-- Index only live, unsampled accepts. The per-dimension totals allow an
-- exact-cut sample to retire even a large backlog without scanning the host.
local holds,changes={},{}
local function estimate(h)
    local values={}
    for i,d in ipairs(dims) do
        values[i]=h['released_'..d]=='1' and '0' or h['startup_estimate_'..d]
    end
    return table.concat(values,':')
end
-- Stage the entire contiguous prefix. Redis does not roll back a script error.
for i=3,#KEYS do
    local e=cjson.decode(ARGV[i-1])
    local seq=uint(e.seq)
    if seq>through+1 then break end
    if seq==through+1 then
        local k=KEYS[i]
        local h=holds[k] or read(k)
        if not matches(h,e,{'org_id','operation_id','box_id','attempt_no','hold_id','host_epoch','ledger_epoch'})
            or h.runner_id~=batch.runner_id or h.region_id~=l.region_id or h.stream_epoch~=batch.stream_epoch then return 'unknown' end
        local accept=e.kind=='accept'
        if (accept and h.state~='held') or (not accept and h.state~='accounted') then return 'unknown' end
        local origin=accept and e.seq or h.accepted_seq
        local outside=uint(origin)>cut
        if outside then
            local old=changes[origin]
            if old==nil then old=redis.call('HGET',index,origin) end
            if (accept and old) or (not accept and old~=estimate(h)) then return 'unknown' end
        end
        local empty=true
        for _,d in ipairs(dims) do
            local n=uint(e[d])
            local allocated=uint(l['allocated_'..d])
            local total='uncovered_'..d
            local startup=uint(h['startup_estimate_'..d])
            if accept then
                if n~=uint(h['req_'..d]) then return 'unknown' end
                l['held_'..d]=decimal(uint(l['held_'..d])-n)
                l['allocated_'..d]=decimal(allocated+n)
                h['remaining_'..d]=decimal(n)
                l[total]=decimal(uint(l[total] or '0')+startup)
                if uint(l[total])>uint(l['held_estimate_'..d]) then return 'unknown' end
            else
                local left=uint(h['remaining_'..d])-n
                h['remaining_'..d]=decimal(left)
                if left>0 then empty=false end
                l['allocated_'..d]=decimal(allocated-n)
                if left==0 and outside and h['released_'..d]~='1' then
                    l['held_estimate_'..d]=decimal(uint(l['held_estimate_'..d])-startup)
                    l[total]=decimal(uint(l[total])-startup)
                    h['released_'..d]='1'
                end
            end
        end
        if accept then
            h.state='accounted'
            h.accepted_seq=e.seq
            count=count+1
            changes[origin]=estimate(h)
        elseif empty then
            h.released='1'
            if outside then
                count=count-1
                changes[origin]=false
            end
        elseif outside then changes[origin]=estimate(h) end
        holds[k]=h
        through=seq
    end
end
if through>uint(l.applied_through) then
    l.revision=decimal(uint(l.revision)+1)
    l.applied_through=decimal(through)
    l.uncovered_count=decimal(count)
    for origin,value in pairs(changes) do
        if value then redis.call('HSET',index,origin,value)
        else redis.call('HDEL',index,origin) end
    end
    for k,h in pairs(holds) do write(k,h) end
    write(key,l)
end
return decimal(through)
