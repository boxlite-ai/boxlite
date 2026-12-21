local key=KEYS[1]
local l=read(key)
local batch=cjson.decode(ARGV[1])
if not matches(l,batch,{'runner_id','host_epoch','ledger_epoch','stream_epoch'}) then return 'unknown' end
local through=uint(l.applied_through)
local holds={}
-- Stage the entire contiguous prefix. Redis does not roll back a script error.
for i=2,#KEYS do
    local e=cjson.decode(ARGV[i])
    local seq=uint(e.seq)
    if seq>through+1 then break end
    if seq==through+1 then
        local k=KEYS[i]
        local h=holds[k] or read(k)
        if not matches(h,e,{'org_id','operation_id','box_id','attempt_no','hold_id','host_epoch','ledger_epoch'})
            or h.runner_id~=batch.runner_id or h.stream_epoch~=batch.stream_epoch then return 'unknown' end
        local accept=e.kind=='accept'
        if (accept and h.state~='held') or (not accept and h.state~='accounted') then return 'unknown' end
        local empty=true
        for _,d in ipairs(dims) do
            local n=uint(e[d])
            local allocated=uint(l['allocated_'..d])
            if accept then
                if n~=uint(h['req_'..d]) then return 'unknown' end
                l['held_'..d]=decimal(uint(l['held_'..d])-n)
                l['allocated_'..d]=decimal(allocated+n)
                h['remaining_'..d]=decimal(n)
            else
                local left=uint(h['remaining_'..d])-n
                h['remaining_'..d]=decimal(left)
                if left>0 then empty=false end
                l['allocated_'..d]=decimal(allocated-n)
                if left==0 and uint(h.accepted_seq)>uint(l.sampled_through) then
                    local field='startup_estimate_'..d
                    local estimate='held_estimate_'..d
                    if h['released_'..d]~='1' then
                        l[estimate]=decimal(uint(l[estimate])-uint(h[field]))
                        h['released_'..d]='1'
                    end
                end
            end
        end
        if accept then h.state='accounted'; h.accepted_seq=e.seq
        elseif empty then h.released='1' end
        holds[k]=h
        through=seq
    end
end
if through>uint(l.applied_through) then
    l.revision=decimal(uint(l.revision)+1)
    l.applied_through=decimal(through)
    for k,h in pairs(holds) do write(k,h) end
    write(key,l)
end
return decimal(through)
