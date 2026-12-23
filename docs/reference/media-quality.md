# Call Quality

How the [web client's](/guide/web-client) calls behave on good and bad
networks, how they come back after an interruption, and what they cost. The
limits that follow are [at the end](#limits).

::: warning What these numbers are
One run of each measurement, on one Linux machine with 4 cores, with the 1.14.0
client in Chromium 159.0.8154.112. The network was **simulated** and the camera
was a film. They show how the client reacts, and compare conditions with each
other. They do not predict what a phone on a train will do. No physical phones,
cameras, headsets or mobile networks were involved, and calls through an SFU
were not measured.
:::

## Networks {#networks}

A video call between two people. Every packet between their browsers passes a
relay that delays, loses and throttles it. After 8 seconds to settle, what one
of them receives is measured for 10 seconds.

| Network | Delay each way | Loss | Bandwidth | First picture after | Picture | Picture frozen | Sound patched | Sends |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| local network | 1 ms, ±0 | 0 % | 100 Mbit/s | 0.5 s | 960×540 | 0 % | 0 % | 1.7 Mbit/s |
| home broadband | 15 ms, ±3 | 0.1 % | 20 Mbit/s | 0.5 s | 640×360 | 0 % | 0.1 % | 2.2 Mbit/s |
| busy Wi-Fi | 25 ms, ±20 | 2 % | 5 Mbit/s | 0.7 s | 640×360 | 0 % | 3.5 % | 1.5 Mbit/s |
| mobile, 4G | 40 ms, ±15 | 1 % | 3 Mbit/s | 0.7 s | 640×360 | 0 % | 1.9 % | 2.3 Mbit/s |
| mobile, 3G | 100 ms, ±30 | 2 % | 0.75 Mbit/s | 1.5 s | 640×360 | 0 % | 2 % | 0.5 Mbit/s |
| very slow | 150 ms, ±40 | 3 % | 0.25 Mbit/s | 1.5 s | 320×180 | 23.1 % | 1.7 % | 0.2 Mbit/s |
| 10 % packet loss | 40 ms, ±10 | 10 % | 3 Mbit/s | 0.7 s | 640×360 | 2.7 % | 5.2 % | 1.6 Mbit/s |

*First picture after* counts from joining. *Sound patched* is the share of
sound the browser had to make up because packets were missing or late. Nobody
listened to these calls; the numbers are the browser's own.

- The browser reduces size and quality to fit the network. Sound kept arriving
  in every case.
- Somewhere between 0.75 and 0.25 Mbit/s the picture starts to freeze. Switch
  the camera off there: sound alone needs a small fraction of that.

## Changing networks {#changing-networks}

The same call on the *mobile, 4G* network, which then fails or changes. The
time counts from the moment there is a working network again, until pictures
flow both ways without gaps.

| Network | Pictures again after |
| --- | --- |
| interrupted for 2 seconds | 1.6 s |
| interrupted for 10 seconds | 2.5 s |
| new network, and the browser reports the change | 4.4 s |
| new network, and the browser does not | 9.4 s |

It stayed the same call every time; nobody had to join again.

## Cost {#cost}

Everyone in a mesh call sends their picture to everyone else, on the *home
broadband* network. One person's browser is measured. The simulated bandwidth
applies to each connection between two people, not to a person's line as a whole.
*Picture frozen* is the average over the pictures received.

| People | Processor | Sends | Receives | Round trip | Picture frozen | Sound patched |
| --- | --- | --- | --- | --- | --- | --- |
| 2 | 0.4 cores | 2.7 Mbit/s | 2.3 Mbit/s | 35 ms | 0 % | 0.1 % |
| 3 | 0.7 cores | 6.8 Mbit/s | 4.6 Mbit/s | 33 ms | 0 % | 0.2 % |
| 4 | 1.0 cores | 9.3 Mbit/s | 5.9 Mbit/s | 51 ms | 0 % | 0.2 % |
| 6 | 1.2 cores | 12.3 Mbit/s | 6.7 Mbit/s | 305 ms | 3.3 % | 3.3 % |

All browsers shared the 4 cores and encoded in software. With six people the
machine itself was at its limit, so that row says more about the machine than
about the network. Computers and phones with video encoding in hardware need
much less processor time; the bandwidth is the same.

## Limits {#limits}

- **Mesh calls: up to 4 people**, the default of `mesh_max_participants`. Four
  people send 9 Mbit/s each in this measurement, which many home connections do
  not have. For more, set up [an SFU](/guide/calls-e2ee#calls), where everyone
  sends once.
- **Bandwidth**: plan 2–3 Mbit/s each way for a good picture between two
  people, and at least 0.75 Mbit/s for a small one.
- **Loss**: up to 2 % did not freeze the picture. At 10 % it stuck now and
  then, and a twentieth of the sound was made up.
- **Delay**: above 150 ms each way, people start to talk over each other. The
  client cannot do anything about that.
- `[calls] max_bitrate_kbps` caps what each picture may use, if your users'
  connections or your TURN server are the bottleneck.

## Running it yourself

```sh
cargo build --release -p ferrixd
cd web && npm ci && npm run build
npm run media                      # everything, several minutes
npm run media -- --only networks   # or reconnect, load
```

It needs the Chromium that Playwright installs, and `ffmpeg` for a film worth
encoding. Raw results: [`web-calls.json`](https://github.com/ferrixd/ferrixd/blob/main/loadtest/results/2026-12-23/web-calls.json).

To check a real call, open `chrome://webrtc-internals` (Chrome, Edge) or
`about:webrtc` (Firefox) while it runs.
