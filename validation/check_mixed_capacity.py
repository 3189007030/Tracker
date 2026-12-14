import argparse
import json
import statistics
from pathlib import Path


def load(directory, name):
    return json.loads((directory / (name + '.json')).read_text())


def check(condition, message):
    if not condition:
        raise SystemExit(message)


def admission(run):
    engine = run['engine_stats_before_cleanup']
    cleaned = run['engine_stats_after_cleanup']
    count = run['requested_peers']
    check(run['state_workload'] == 'mixed' and not run['network_used'], 'wrong workload')
    check(run['accepted'] == engine['peers'] == count, 'admission interrupted')
    check(engine['swarms'] * 200 == count * 105, 'swarm shape changed')
    check(run['logical_delayed_peer_visible_600s'] and run['logical_delayed_peer_visible_1800s'], 'lost retained peer')
    check(cleaned['swarms'] == cleaned['peers'] == cleaned['estimated_bytes'] == 0, 'incomplete reclamation')
    rejects = sum(cleaned['rejected_' + reason] for reason in ['memory', 'peers', 'swarms', 'swarm_peers'])
    check(rejects * 1000 < count and cleaned['rejected_busy'] * 10000 < count, 'refusal gate')
    return dict(peers=count, swarms=engine['swarms'], hwm_kib=run['admission_phase_vmhwm_kib'],
                p99_us=run['sampled_p99_micros'], engine_bytes=engine['estimated_bytes'],
                rejected=rejects, busy=cleaned['rejected_busy'], refreshes=run.get('mixed_refreshes', 0),
                peers_returned=run.get('mixed_returned_peers', 0), remaining=cleaned['peers'])


def loop(directory, version, index):
    key = f'{version}-{index}'
    for family in ('v4', 'v6'):
        check(load(directory, f'loop-{family}-{key}')['ok'], 'wire verification failed')
    run = load(directory, 'loop-' + key)
    stats = load(directory, 'loop-stats-' + key)
    check(run['configured_rps'] == 2700 and run['actual_attempted_rps'] >= 2430, 'insufficient rate')
    check(not run['budget_exhausted'] and run['protocol_success_rate'] > 0.999, 'protocol success')
    req = stats['requests']
    eng = stats['engine']
    busy = req['http_busy'] + eng['rejected_busy']
    check(busy * 10000 < run['attempted'], 'busy gate')
    service = stats['service_time']
    total = sum(service['bucket_counts'])
    check(total == service['count'] and total > 0, 'missing service timing')
    cumulative = 0
    for ceiling, frequency in zip(service['bucket_upper_micros'], service['bucket_counts'], strict=True):
        cumulative += frequency
        if cumulative * 100 >= total * 99:
            break
    return dict(service_p99_us=ceiling, attempted=run['attempted'], success=run['protocol_success'], busy=busy,
                p99_ms=run['latency_p99_ms_upper_bound'], business_failures=req['business_failures'],
                throughput_rps=round(run['actual_success_rps'], 1))


def main():
    parser = argparse.ArgumentParser(description='Validate guarded mixed registry and local wire benchmark receipts.')
    parser.add_argument('directory', type=Path)
    args = parser.parse_args()
    d = args.directory
    before = [admission(load(d, f'base{i}')) for i in range(1, 4)]
    after = [admission(load(d, f'exact1200000.{i}')) for i in range(1, 4)]
    ladder = [admission(load(d, f'exact{i}')) for i in (2000000, 2500000, 3000000, 3500000)]
    check(all(r['peers'] == 1200000 for r in before + after), 'different baseline size')
    check(all(r['refreshes'] == 100000 and r['peers_returned'] > 0 for r in after + ladder), 'missing refresh checks')
    check(all(r['engine_bytes'] < 0.75 * 1024**3 for r in after), 'logical charge gate')
    # Keep the initial 12 s fixed-order trials separate from the longer counterbalanced trials.
    pilot = {v: [loop(d, v, i) for i in range(1, 4)] for v in ('old', 'new')}
    wire = {v: [loop(d, v, i) for i in range(4, 10)] for v in ('old', 'new')}
    def ratio(new, old, metric):
        def median(values):
            return statistics.median(row[metric] for row in values)
        return median(new) / median(old)
    rss = ratio(after, before, 'hwm_kib')
    latency = ratio(after, before, 'p99_us')
    network = ratio(wire['new'], wire['old'], 'p99_ms')
    processing = ratio(wire['new'], wire['old'], 'service_p99_us')
    jobs = ('balanced', 'old', 'fmt', 'tests', 'clippy', 'release', 'exact', 'loop')
    minimum = min(int((d / f'{job}.min').read_text()) for job in jobs)
    check(all(int((d / f'{job}.rc').read_text()) == 0 for job in jobs), 'failed job')
    print(json.dumps(dict(baseline=before, candidate=after, ladder=ladder, pilot=pilot, loopback=wire,
                          processing_p99_ratio=round(processing, 3),
                          rss_reduction_pct=round((1-rss)*100, 2), p99_ratio=round(latency, 3),
                          network_p99_ratio=round(network, 3), minimum_available_kib=minimum), indent=2))
    check(rss <= 0.7 and latency <= 1.10 and network <= 1.10 and processing <= 1.10, 'comparison failed')
    check(minimum >= 512 * 1024, 'host headroom failed')


if __name__ == '__main__':
    main()
