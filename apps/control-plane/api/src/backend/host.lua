local reg, snap, ledger, hold = unpack(KEYS)
local h, ctrl, now, required = cjson.decode(ARGV[1]),ARGV[2],uint(ARGV[3]),cjson.decode(ARGV[4])
local i,s,l,old = read(reg),read(snap),read(ledger),read(hold)
if old.state then return 'unknown' end
local function decline()
    h.state='closed'
    write(hold,h)
    return 'unavailable'
end
local identity = {'runner_id','region_id','host_epoch'}
local generation = {'runner_id','region_id','host_epoch','ledger_epoch','stream_epoch'}
if not matches(i,h,identity) or not matches(s,h,generation) or not matches(l,h,generation)
    or l.policy_version ~= h.policy_version or i.draining ~= '0' or s.accepting_create ~= '1'
    or s.health ~= 'ready' or i.control_rev ~= ctrl or s.applied_control_rev ~= ctrl
    or s.snapshot_seq ~= l.applied_snapshot_seq or s.sampled_through ~= l.sampled_through
    or uint(l.sampled_through)>uint(l.applied_through) or uint(s.acked_seq)>uint(l.applied_through)
    or uint(s.acked_seq)>uint(s.event_seq) or uint(s.sampled_through)>uint(s.event_seq)
    or uint(i.route_until_ms)<=now or uint(s.heartbeat_valid_until_ms)<=now
    or uint(s.snapshot_valid_until_ms)<=now or uint(s.snapshot_at_ms)>now or uint(s.heartbeat_at_ms)>now then
    return decline()
end
local caps = {}
for _,cap in ipairs(cjson.decode(i.capabilities)) do caps[cap]=true end
for _,cap in ipairs(required) do if not caps[cap] then return decline() end end
local updates = {revision=decimal(uint(l.revision)+1)}
for _,d in ipairs(dims) do
    local physical = uint(s['physical_'..d])
    local remaining = physical - uint(s['reserved_'..d]) - uint(s['host_overhead_'..d])
    local pending = uint(s['pending_start_'..d])
    if d == 'disk_bytes' then pending = pending + uint(s.pending_write_bytes) end
    local held = uint(l['held_'..d])+uint(h['req_'..d])
    local estimate = uint(l['held_estimate_'..d])+uint(h['startup_estimate_'..d])
    if physical ~= uint(i['physical_'..d]) or held > remaining-uint(l['allocated_'..d])
        or estimate > remaining-uint(s['usage_'..d])-pending
        or (l.applied_through==l.sampled_through and l['allocated_'..d] ~= s['allocated_'..d])
        then return decline() end
    updates['held_'..d]=decimal(held)
    updates['held_estimate_'..d]=decimal(estimate)
end
write(hold,h)
write(ledger,updates)
return 'ok'
