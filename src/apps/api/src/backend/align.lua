local reg,snapshot,ledger,index=unpack(KEYS)
local i,s,l=read(reg),read(snapshot),read(ledger)
local id,now=ARGV[1],uint(ARGV[2])
if i.runner_id~=id or not matches(i,s,{'runner_id','region_id','host_epoch'})
    or not matches(s,l,{'runner_id','region_id','host_epoch','ledger_epoch','stream_epoch'})
    or not i.control_rev or i.control_rev~=s.applied_control_rev or s.health~='ready'
    or uint(s.heartbeat_at_ms)>now or uint(s.heartbeat_valid_until_ms)<=now
    or uint(s.snapshot_at_ms)>now or uint(s.snapshot_valid_until_ms)<=now
    or uint(s.pending_start_disk_bytes)~=0 then return 'invalid' end
local through,cut,old=uint(l.applied_through),uint(s.sampled_through),uint(l.sampled_through)
local seq,adopted=uint(s.snapshot_seq),uint(l.applied_snapshot_seq)
local count=uint(l.uncovered_count or '0')
if seq==0 or seq<adopted or cut<old or old>through or (seq==adopted and cut~=old)
    or cut>uint(s.event_seq) or uint(s.acked_seq)>uint(s.event_seq)
    or uint(s.acked_seq)>through or (not l.uncovered_count and old<through)
    or redis.call('HLEN',index)~=count then return 'invalid' end
if cut>through then return 'events' end
for _,d in ipairs(dims) do
    if uint(i['physical_'..d])~=uint(s['physical_'..d])
        or (cut==through and uint(l['allocated_'..d])~=uint(s['allocated_'..d])) then return 'invalid' end
end
if seq==adopted then return s.snapshot_seq end

-- Never advance applied_through from a physical sample. Subtract only the
-- outstanding part of each covered estimate, including partial releases.
local remove,covered={},{0,0,0}
if cut==through then
    for j,d in ipairs(dims) do covered[j]=uint(l['uncovered_'..d] or '0') end
elseif cut>old then
    -- Bound the work of a single script. A later exact-cut sample is O(1).
    if count>4096 then return 'refresh' end
    local sum={0,0,0}
    for origin,encoded in pairs(read(index)) do
        local n=uint(origin)
        if n<=old or n>through then return 'invalid' end
        local vector={string.match(encoded,'^(%d+):(%d+):(%d+)$')}
        for j=1,3 do
            local x=uint(vector[j])
            sum[j]=sum[j]+x
            if n<=cut then covered[j]=covered[j]+x end
        end
        if n<=cut then remove[#remove+1]=origin end
    end
    for j,d in ipairs(dims) do
        if sum[j]~=uint(l['uncovered_'..d] or '0') then return 'invalid' end
    end
end
for j,d in ipairs(dims) do
    local total=uint(l['uncovered_'..d] or '0')
    local estimate=uint(l['held_estimate_'..d])
    if total>estimate or (count==0 and total~=0) then return 'invalid' end
    l['held_estimate_'..d]=decimal(estimate-covered[j])
    l['uncovered_'..d]=decimal(total-covered[j])
end
l.uncovered_count=decimal(cut==through and 0 or count-#remove)
l.applied_snapshot_seq=s.snapshot_seq
l.sampled_through=s.sampled_through
l.revision=decimal(uint(l.revision)+1)
if cut==through then redis.call('UNLINK',index)
elseif #remove>0 then redis.call('HDEL',index,unpack(remove)) end
write(ledger,l)
return s.snapshot_seq
