# Trip risk: how the odds are made and how far to trust them

The Route finder shows three routes for a trip (fastest, best trade, safest) with
the chance of losing the ship on each and the system where that chance is highest.
This page says what the numbers mean, how they were tested, and where they fail.

Code: `src/starmap/trip_risk.rs` (odds and planner), `src/app/trip_risk.rs`
(inputs and public counts), `src/ui/trip_risk.rs` (panel).
Table: `assets/risk/trip_risk.psv`, built by `scripts/trip_risk/`.

## From public records to odds for one ship

Losses are public one by one. Survivors are not: EVE publishes only how many ships
arrived in each system. So the odds are built in three steps.

1. **Any ship, one arrival (measured).** For each system and four-hour part of the
   day: ships lost at a gate to other players, divided by arrivals, over the last 90
   days. Quiet systems borrow from their constellation, region and security band until
   they have enough losses of their own. If the last public hourly counts are at hand, a
   small formula moves the odds up or down.
2. **This hull and cargo (part measured, part assumed).** Which hulls are killed in a
   system is measured. Which hulls *pass* is not public anywhere. The table carries an
   assumed share of traffic per hull (freighters 4% of high-security jumps, frigates and
   shuttles 37%, and so on; rows starting `hull|`). If the true share is half the
   assumed one, the true odds are double. That is why the panel shows a range: a factor
   of 2 each way, 2.5 for haulers, 3 for capitals, 4 for freighters. One share is used
   for every system in a security band, so it does not affect which route is better for a
   given ship inside that band. Hulls that crowd onto certain routes would break that. As a
   check, ships killed in declared wars, where attackers do not pick by cargo, show nearly
   the same mix on the routes between trade hubs as elsewhere (haulers 1.1 times the share,
   transports 0.9, freighters 1.2). For freighters that rests on 67 kills, hence the wide
   range: a freighter's odds in Uedama may well be several times better than the middle
   number says.
3. **A whole trip.** The chance of losing the ship in at least one of the entered
   systems, treating them as independent.

Cargo value matters only in high security, where attackers lose their own ships and
pick targets. It is measured by comparing the cargo of ganked haulers with the cargo of
haulers killed for other reasons (war targets, low-security camps).

What the odds describe is the *average* pilot of that hull. A scouted, webbed or
cloaked trip is safer; autopilot is worse. Nothing public says by how much.

## Which losses count

A loss counts when other players killed the ship within 250 km of a stargate (500 km in
null security). It is left out when it says nothing about travel, checked in this order:

| Left out | Why |
|---|---|
| No players among the attackers | rats, not a camp |
| Police among the attackers | the victim was the criminal |
| Away from a gate | stations, structures, mining, missions, sites |
| Capsules | the ship was already counted |
| Declared wars and militia fights in high security | a traveller is not a target |
| Attackers from the pilot's own corporation | not a camp |
| The pilot also shot someone there within 20 minutes | a fight, not a trip |
| Both sides lost ships in 10 minutes (combat hulls) | a fight |
| Eight or more losses on one side in 10 minutes | a fleet battle |
| Combat hull in high security, clean attackers, no police answer | a legal target |

About 100 examples were read by eye, and 92% of high-security freighter and transport
kills by players fall within 500 km of a gate. Known gaps: ships killed undocking
(about 93 small ships a day in high security) and by gate rats alone are not counted.

## The public "last hour" is really two hours

ESI's `system_kills` and `system_jumps` say "last hour". Matched against the loss
records, each count covers two hours, from about 2 h 50 min to about 52 min before it is
published. 39,732 lone kills appeared in exactly two hourly snapshots and 2,792 in one.
Jump counts behave the same way and count each arrival once. The table and the formula
allow for this.

## Test

The table was frozen on 30 June 2026 and scored on 1 July to 28 September 2026:
200.7 million jumps and 148,233 travel losses.

### Does "1 in 100" mean 1 in 100?

One arrival, any ship, with public counts:

| Odds shown | Average said | Happened | Lost | Lost / expected (95% range) |
|---|---|---|---|---|
| safer than 1 in 100,000 | 1 in 242,000 | 1 in 251,000 | 307 | 0.97 (0.85 to 1.09) |
| 1 in 30,000 to 100,000 | 1 in 55,000 | 1 in 36,000 | 578 | **1.51** (1.30 to 1.77) |
| 1 in 10,000 to 30,000 | 1 in 17,000 | 1 in 11,000 | 1,070 | **1.62** (1.43 to 1.92) |
| 1 in 3,000 to 10,000 | 1 in 4,500 | 1 in 3,900 | 3,648 | 1.17 (1.09 to 1.26) |
| 1 in 1,000 to 3,000 | 1 in 1,600 | 1 in 1,600 | 24,536 | 1.01 (0.99 to 1.03) |
| 1 in 300 to 1,000 | 1 in 580 | 1 in 590 | 50,661 | 0.98 (0.96 to 1.00) |
| 1 in 100 to 300 | 1 in 190 | 1 in 192 | 40,815 | 0.99 (0.96 to 1.01) |
| 1 in 30 to 100 | 1 in 63 | 1 in 57 | 19,042 | 1.09 (1.04 to 1.14) |
| riskier than 1 in 30 | 1 in 20 | 1 in 23 | 7,576 | 0.89 (0.82 to 0.95) |

In total 1.005 losses for each one expected with counts, 0.949 without. The two weak
rows are high-security systems where a new gank camp appeared after the table was
frozen: Eredan had 3 losses from April to June and 471 in July.

Which hull is lost holds less well. Expected against actual losses per hull were mostly
within 15% in low and null security. High security lost more combat ships than expected
(cruisers 516 against 346), and low security more deep space transports (1,245 against
826). This checks the victims only. Nothing public can check odds per *passing* hull.

### Does it rank danger better?

Share of all losses inside the riskiest 1%, 5% and 10% of jumps, and the chance that a
lost ship sat in a riskier-rated jump than a random one (50% is a coin toss):

| | 1% | 5% | 10% | Ranks right |
|---|---|---|---|---|
| Table with public counts | 22% | 48% | 63% | 89.5% |
| Table alone (offline) | 20% | 46% | 62% | 88.9% |
| Kills in the public "last hour" | 3% | 21% | 36% | 66.8% |
| Kills in the true last hour (needs a live feed) | 7% | 31% | 45% | 68.0% |
| The app's threat score before this work | 4% | 14% | 19% | 54.8% |

### Do the routes lose fewer ships?

100 random hours, 160 origin and destination pairs. Losses per 1,000 trips, any ship,
counted from what happened in those systems in those hours:

| Trip | Route | Jumps | Lost per 1,000 |
|---|---|---|---|
| Trade hub to trade hub | Shortest | 11.1 | 26.5 |
| | High security only (the app's "Safest") | 18.1 | 3.9 |
| | Forecast, middle setting | 16.0 | 7.9 |
| | Forecast, careful setting | 17.8 | 4.3 |
| High to low security | "Safest", avoiding threatened systems | 23.1 | 7.7 |
| | Forecast, middle setting | 19.4 | 8.2 |
| | Forecast, careful setting | 22.2 | 6.3 |
| High to null security | "Safest", avoiding threatened systems | 37.2 | 35.1 |
| | Forecast, middle setting | 31.8 | 20.8 |
| Null to null security | "Safest", avoiding threatened systems | 31.5 | 37.9 |
| | Forecast, middle setting | 25.6 | 18.5 |

The middle setting accepts 1,000 extra jumps to save one ship, the careful one 3,000. In
the app that number comes from the value of the ship and cargo and of the pilot's hour.
Between trade hubs plain "high security only" is already as good as the forecast.

### The same test on another period, and whole trips

A second table was frozen on 30 April 2026 and scored on May and June, after the method
was fixed. One arrival: 0.92 losses for each one expected in total, every row between
0.74 and 1.13. Ranking: 90.4% against 67.6% for "last hour" kills and 55.9% for the old
score. Routes: high to null 19.9 lost per 1,000 against 31.2 for "Safest"; between trade
hubs "Safest" won, 1.2 against 2.0 (middle setting) and 1.5 (careful setting).

Whole trips on the middle setting, lost against expected (95% range):

| Odds shown for the trip | July to September | May and June |
|---|---|---|
| 1 in 1,000 to 3,000 | **3.14** (1.32 to 6.13) | **1.67** (1.19 to 2.07) |
| 1 in 300 to 1,000 | **2.37** (1.51 to 3.31) | 1.24 (0.93 to 1.57) |
| 1 in 100 to 300 | 1.45 (1.14 to 1.76) | 0.83 (0.71 to 0.97) |
| 1 in 30 to 100 | 0.92 (0.86 to 0.98) | 0.90 (0.84 to 0.98) |
| riskier than 1 in 30 | 0.87 (0.80 to 0.95) | 0.90 (0.82 to 0.97) |

So a planned trip shown as 1 in 50 is about that. **A planned trip shown as safer than
1 in 300 was lost 1.2 to 3.1 times as often as shown.** Two causes: a planner drawn to
systems that look safe finds the ones whose danger is new, and many trips share the same
few systems. The size changes too much between periods to correct the number itself, so
the cautious end of the range is doubled for such trips.

### Sealed test: 1 October to 20 December 2026

Run once on the shipped table (losses to 30 September 2026) by someone other than its author,
on records the author never opened. Nothing was refitted. 185.1 million jumps and
130,406 travel losses.

- **Total.** 1.02 losses for each one expected with public counts, 1.005 offline. Every row of
  the odds table lay between 0.88 and 1.16 with counts. Offline, the two safest rows and the
  riskiest were too gloomy (0.59, 0.79 and 0.74).
- **Ranking.** 90.1% with counts and 89.6% offline, against 65.9% for "last hour" kills and
  54.1% for the old score. The riskiest 10% of jumps held 65% of losses, against 18% for the
  old score.
- **Whole planned trips.** Rows safer than 1 in 300 were not understated this time: 0.86 and
  0.92, with too few losses above 1 in 3,000 to say. July to September remains the warning, so
  the wide cautious end stays.
- **By hull, victims only.** High-security freighters were too gloomy (697 expected, 461 lost)
  and blockade runners much too gloomy (214 against 80). Low-security deep space transports
  were understated (901 against 1,237).

Losses per 1,000 trips, any ship, 100 random hours:

| Trip | "Safest" | "Safest", avoiding threatened | Forecast, middle | Forecast, careful |
|---|---|---|---|---|
| Trade hub to trade hub | 1.5 | 1.4 | 2.5 | 1.3 |
| High to low security | 7.1 | 7.0 | 7.0 | 6.3 |
| High to null security | 34.9 | 34.9 | 18.3 | 16.5 |
| Null to null security | 42.8 | 42.6 | 22.0 | 20.9 |

## Known limits

- **New camps.** A frozen table cannot know about a camp that started last week. Public
  counts help, but arrive one to three hours late. In the same test, refreshing the table
  every day and adding a live loss feed raised the ranking from 89.5% to 91.1% overall
  and from 90.5% to 94.5% in high security (tree model, measured the same way).
- **The table ages.** Rebuild it every release. Month to month the odds of a system
  correlate at 0.89.
- **Hull odds** rest on the assumed traffic shares above. Only pilots' own trips, shared
  with consent, could replace them.
- **Unreported losses.** About 6% of player kills never reach the public archive.
- **Time** is estimated at fixed minutes per jump for each hull.
- The gateway term (low-security systems between two high-security exits) was added after
  seeing July to September results. It changed the overall score by 0.1%, but that period is
  no longer fully unseen. The clean test is the next section.

## Rebuild

```bash
export TRIP_RISK_DATA=/path/to/work    # dl/ holds the static data, data/ the results
cd scripts/trip_risk
python3 refdata.py                                # types, prices, gate positions
python3 reduce_losses.py 2026-02-15 2026-09-30    # one short row per loss
python3 reduce_hourly.py 2026-02-15 2026-09-30    # jumps and kills per system and hour
python3 grid.py 2026-02-15 2026-09-30
python3 build_table.py 2026-04-15 2026-09-28 "(3,60,15,45,30,75,8)" 2026-10-01 trip_risk.psv
python3 score_table.py trip_risk.psv FIRST LAST --routes 100
python3 reference.py trip_risk.psv trip_risk_reference.json 97   # test fixture
```

`TRIP_RISK_SEAL` (default `2026-10-01`) stops every script from reading later days, so a
test period stays unseen until someone lifts it on purpose. Needs numpy, pandas, scipy,
lightgbm, orjson and requests.
