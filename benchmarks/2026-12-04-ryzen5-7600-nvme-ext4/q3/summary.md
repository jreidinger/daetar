
| Config | N | Wall Med (s) | Min..Max (s) | IQR (s) | Diff% | Verdict | Durable Med (s) | Dur Verdict | Input % | User (s) | Sys (s) | Max RSS (MB) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| large_sync | 8 | 0.178 | 0.154..0.184 | 0.021 | 0.0% | baseline | 0.191 | baseline | 14.9% | 0.009 | 0.068 | 13.8 |
| large_no_fadvise | 8 | 0.069 | 0.068..0.100 | 0.002 | -61.0% | better | 0.168 | noise | 38.2% | 0.008 | 0.057 | 13.7 |
| large_sync_range | 8 | 0.093 | 0.082..0.121 | 0.020 | -48.1% | better | 0.107 | better | 29.7% | 0.010 | 0.065 | 13.8 |
| large_double | 8 | 0.065 | 0.063..0.083 | 0.008 | -63.6% | better | 0.158 | noise | 42.5% | 0.015 | 0.064 | 13.8 |

| Config | N | Wall Med (s) | Min..Max (s) | IQR (s) | Diff% | Verdict | Durable Med (s) | Dur Verdict | Input % | User (s) | Sys (s) | Max RSS (MB) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| large_sync | 8 | 0.430 | 0.405..0.439 | 0.028 | 0.0% | baseline | 0.746 | baseline | 11.4% | 0.276 | 1.195 | 38.2 |
| large_no_fadvise | 8 | 0.436 | 0.409..0.440 | 0.020 | +1.3% | noise | 0.757 | noise | 11.2% | 0.282 | 1.191 | 38.1 |
| large_sync_range | 8 | 0.437 | 0.408..0.511 | 0.034 | +1.4% | noise | 0.776 | noise | 10.8% | 0.279 | 1.191 | 38.0 |
| large_double | 8 | 0.434 | 0.403..0.458 | 0.032 | +0.9% | noise | 0.754 | noise | 11.2% | 0.293 | 1.186 | 38.2 |
