# Simulated receiver comparisons on bb93f2c

OFF vs pre-05b7a2e sender-paired output, byte equality of numeric rows with labels
including ranges. Motion 160/160, stream 12/12.

ON vs OFF, exact Playback equality including all completion times, 16 phases.
Every cell counts identical rows, zero changes and zero skips throughout.

| us per call | R1 full / half holes | full recordings | quiet | below 200 incl clean | rest | start |
|---|---|---|---|---|---|---|
|0|384 / 384|128|128|256|480|1248|
|200|384 / 384|128|128|256|480|1248|
|1000|384 / 384|128|128|256|480|1248|
|2500|?|?|?|?|480|1248|

Use SEAM_RECEIVER_ROWS=1 and SEAM_LINK_TRACES with e1 through e4 for first_reading and gate_starts.
Only 7744 pairs have nonzero cost. Crossings use restarted sequence numbers.

weak_link_bench.rs 598?617 records the whole configured service time for a movement step,
excluding simulated stalls. The same Calls window (motion_skip.rs 17?43) takes the lower
median of 5?9 samples at most 5 s old. A barrier preserves samples even on peer change
(lines 260?268). No sleep reset beyond clock expiry. One spike cannot dominate nine calls.
engine.rs 4358?4359 and 4400?4407 time move_rel_checked alone. Waiting, locks outside
the call, crossing checks, keys, clicks, keepalives and no-op movements add no samples.
A flushed move at 5053 has no window, unlike play at 679?685. The simulator can overestimate
real measured work. These comparisons test the rule, not OS timing.

## Controls (c.txt)

Tables from PAIR use 16 phases, median[min,max] or constant. Time in us,
best and worst age changes ON minus OFF while moving. Frozen frames count
unchanged 60 Hz frames during motion, steps in reports at 1 kHz, distance
is total travel. Finish gain is OFF minus ON last completion, important
when motion ends at release. LargerCount counts literal step failures.
All rows verify order, jumps and omitted points against OFF and exact final travel.
Zero skips require identical Playback. UDP sends each third report, TCP each
report. Both are timing fixtures. The burst drains over 2205 us.

Control suffix 0 means no keepalive, 1 just before first movement (veto),
2 mid-burst (no veto). At 300 ms the gain is 242500 us, at 2 s 996000 us.
The larger step fails the literal test in both. A direct Recovery::stretch
check with nine 1 ms samples accepted 201 and 210 waiting calls, refused
190, 199 and 200. Only the first two exceed 200 ms.

## Sustained (d.txt)

held-stride-holeMs-tailMs. Tail 0 stops the hand at release, 2100 continues.
lost drops UDP packets generated inside the hole. All 384 lost pairs identical.
704/1536 held pairs skip (0/0/64/160/224/256 by increasing cost), all 704
fail literal step, none increases frozen frames. At 2 s TCP 500 us continuing,
the maximum transient age reduction is 1994 ms, phase 0 step 34 to 2016.
This includes ordinary movement in the same display frame. No age benefit
at zero cost. The model drains to completion without a queue cap.

## Trains (e.txt)

train-stride-count-holeMs-gapMs. Rates per second of input duration,
share of hand travel omitted = stride times omitted / total travel.
Of 1024 pairs, 320 skipped and increased largest step. 240 increased
frozen frames. TCP 10 x 400 ms, 500 ms apart, 1000 us, phase 15
reduces age by up to 398 ms but increases frozen frames from 23 to
143 and step from 17 to 415. The simulator has no real queue cap.

## Fast mice (f.txt)

link-Hz-history-holeUs. At 2500 us per call, false skips on short starts
out of 576 per link were UDP 0, TCP with keepalives 0, TCP alone 160.
All were slow starts, 32/64 at 2 kHz, 64/64 each at 4 and 8 kHz.
No skips on unseen or known starts. Even 20 ms at 4 kHz can trigger
when later reports also arrive in the 50 ms proof window. Do not enable
by default. All 96 long continuous UDP controls skipped.

The fast run uses the same paced warmup before the rest on every link.
TCP resumes unpaced. Steps and distance here use thousandths of a unit,
1000 units/s. Exact completions detect changes below the 1 ms age grid.
Frozen frames use the fast hand clock outside the imposed rest. At high
rates virtual backlog can exceed a real queue. These are rule probes.

## Estimate errors

Direct Recovery::stretch on 250 waiting calls after a proven gap, scripted
cost samples, no display model. At quarter estimate 250 us vs 1000 real
no skip, 250 ms service. Fourfold 1000 vs 250 skips to one, 62.5 to 0.25 ms.
Four samples or age 5.1 s refuse. One 50 ms spike among eight 50 us calls
refuses, five spikes accept, even if service is back to 50 us. Rising
50 to 1000 us switches on at the fifth new sample, falling switches off
at the fifth. Each is a fresh decision, not repeated attempts on a spent
proof. These are isolated decisions, not measured completion traces.

## Ordered events (h.txt)

160 pairs. One stream marker represents a wheel, two represent down/up.
All IDs once, ordered at exact positions, every held point preserved.
At 500 us two jumps bracket the click, drag or wheel. Key held and crossing
produce none. No old epoch after crossing even with a stale packet.
The direct prefix check accepts an inside turn and rejects a border return,
exit or path on the border. engine.rs 4292?4303 checks focus and the
receiver baseline. focus.rs 3402?3425 covers keys and buttons including
relayed holds. play uses paired markers at queue order, no real key state,
wheel amount, lost-partner release, or OS disconnect handling tested.

## Release span (i.txt)

span-stride-us, 2 s held, hand stops. Service costs 0 through 2500 us.
UDP 2500 us, phase 15, 100 ms drain still omits 375 points and saves
937.5 ms to finish. A 500 ms drain there produces no skip.

## Proof window (j.txt)

TCP after a slow warmup and 250 ms rest, 2500 us service. Every condition
agreed across 16 phases. With keepalives zero skips throughout. Without
keepalives and no hole, zero at 1/2 kHz, one at 4/8 kHz. At 1 kHz zero
for 100/126/140/150 ms, one for 160/180/199 ms. The last three credit
160+40, 180+20, 199+1 held plus ordinary reports. A separate Recovery
fed the same arrivals first becomes eligible at 80+120 for 4 kHz 20 ms,
0+200 with no hole. The 50 ms window includes normally arriving reports
(motion_skip.rs 164?177). The 150 ms fixture has 1.5 ms ordinary latency.

Of the train pairs with more frozen frames, none at 0 or 200 us.
At 1000 us 128 pairs add median 50, maximum 120 frames with median 303,
maximum 398 ms peak transient age reduction. At 2500 us 112 pairs add
median 66, maximum 95 frames with median 393, maximum 1400 ms reduction.
Each statistic uses the same affected subset, maxima may differ in phase.

## Reading step size and reproducing the rows

All PAIR paths are monotone. Every shown position is an original cumulative
hand sample, in increasing sequence order. Thus each frame step, including
the largest, is exactly the hand travel between its two displayed captures
(backlog plus new motion through that capture). It cannot exceed the travel
available since the previous displayed capture. The distance column is the
whole stroke total, not a bound for an individual gap. No claim about
unobserved turns or overshoot on hardware follows.

Set SEAM_RECEIVER_ROWS and SEAM_SENDER_MATRIX to 1, SEAM_LINK_TRACES to
the four-trace directory. Run seam-daemon release library tests filtered
to recorded_link_bench::receiver::, recorded_link_bench::distilled and
recorded_link_bench::stream::sender::previous_rows with one test thread
and nocapture. Each PAIR prints case, cost, phase, jumps, omitted, peak
ages, best/worst age changes, frozen counts, steps, last completions,
total travel and literal failure. Paired columns always put OFF first.
The combined release rerun passed 17 tests and matched all 6144 phase
records from separate runs plus 10752 gate pairs and 12 stream rows.
