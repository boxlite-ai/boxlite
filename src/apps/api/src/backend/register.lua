local input = cjson.decode(ARGV[1])
local old = read(KEYS[1])
if old.runner_id then
    if not matches(old,input,{'runner_id','vm_instance_id','region_id','project_id','zone','data_disk_ref'}) then
        return 'wrong_identity'
    end
    local same = old.process_id == input.process_id
    if (same and old.host_epoch ~= input.host_epoch)
        or (not same and uint(old.host_epoch) >= uint(input.host_epoch)) then return 'stale' end
    if same then
        if old.binary_digest ~= input.binary_digest then return 'changed' end
        if not matches(old,input,{'rpc_addr','image_digest','physical_cpu_milli','physical_mem_mib','physical_disk_bytes',
                                  'capabilities','supported_wire_formats','runtime_version','rpc_version'}) then return 'changed' end
        if uint(old.route_until_ms)>uint(input.route_until_ms) then input.route_until_ms=old.route_until_ms end
    end
    -- Only a separate, versioned control decision can lift a drain.
    if old.control_rev==input.control_rev and old.draining~=input.draining then
        return 'control_conflict'
    end
    if uint(old.control_rev)>=uint(input.control_rev) then
        input.control_rev=old.control_rev
        input.draining=old.draining
    elseif old.draining=='1' and input.draining~='1' then return 'control_conflict' end
end
local ledger=read(KEYS[2])
local position=false
if matches(ledger,input,{'runner_id','region_id','host_epoch'})
    and ledger.ledger_epoch==ARGV[2] and ledger.stream_epoch==ARGV[3] then
    local n=uint(ledger.applied_through)
    if n<uint(ARGV[4]) or n>uint(ARGV[5]) then return 'inconsistent_position' end
    position=ledger.applied_through
end
write(KEYS[1],input)
return {input.control_rev,input.draining,position}
