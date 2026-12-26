-- Same TOPSIS weights as scheduler/score.rs. Apply the threshold to the
-- current sample and commitments, without changing the candidate order.
local function host_score(cpu, mem, used, total, load, cpu_usage, mem_usage, holds)
    if not cpu or not mem or not used or not total or total == 0 or not load or not holds then
        return nil
    end
    cpu, mem = cpu / 100, mem / 100
    local disk = used / total
    local best, worst = 0, 0
    local function metric(value, weight, ideal, critical)
        best = best + weight * (value - ideal)^2
        worst = worst + weight * (value - critical)^2
    end
    metric(cpu, 0.25, 0, 1)
    metric(mem, 0.40, 0, 1)
    metric(disk, 0.40, 0, 1)
    metric(disk, 0.03, 1, 5)
    metric(cpu_usage, 0.03, 0, 1)
    metric(mem_usage, 0.03, 0, 1)
    metric(math.min(holds,4) / 4, 0.10, 0, 1)
    local excess = math.max(0,cpu-0.90) + math.max(0,mem-0.75) + math.max(0,disk-0.75)
    local penalty = math.exp(-15 * excess - 0.1 * math.max(0,load / 1000 - 0.7))
    return math.floor(100 * math.sqrt(worst) / (math.sqrt(best) + math.sqrt(worst)) * penalty + 0.5)
end
