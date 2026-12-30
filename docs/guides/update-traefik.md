# Move Traefik from 3.6 to 3.8

New installs start Traefik 3.8. A Traefik that already runs keeps its version until you change it, because Temuku never replaces a proxy.

The route files of Temuku work on both versions without a change. So does `acme.json`: 3.8 uses the certificates of 3.6, and 3.6 those of 3.8. Every site is away for a few seconds while the container is replaced. Do not deploy an app meanwhile.

## What changes in Traefik

From the [migration notes](https://doc.traefik.io/traefik/migrate/v3/), for a proxy that serves files like those of Temuku:

- A path like `/x/.;a/y` becomes `/x/y` before a route is chosen, and the app gets `/x/y` too. Closed paths stay closed.
- A request with more than 500 header values gets `431`. A `CONNECT` request gets `501`.
- `Upgrade: h2c` no longer reaches an app.

Read the notes yourself if you use Kubernetes, Swarm, plugins, TLS options, or basic auth with very long passwords.

These flags stay as they are: `forwardedHeaders.trustedIPs`, `http.encodequerysemicolons`, `http2.maxConcurrentStreams`, `http3`, `providers.file`, HTTP and DNS challenges with `propagation`, `api` and `ping`.

## With a compose file

1. Copy the compose file and the storage file of every certificate resolver. For the proxy that Coolify made:

   ```sh
   cd /data/coolify/proxy
   mkdir -m 700 before-3.8 && cp -p docker-compose.yml acme*.json before-3.8/
   ```

2. Change the one line with the image:

   ```diff
   -    image: 'traefik:v3.6'
   +    image: 'traefik:v3.8'
   ```

   To count the requests of each app too, also add the lines under [Metrics](#metrics) now. Then the sites are away only once.
3. Download first, so that only the replacement takes the sites away:

   ```sh
   docker compose config -q && docker compose pull && docker compose up -d
   ```

4. [Check](#check).

## With docker run

The Traefik that the Temuku installer started is the container `temuku-proxy`. Its routes and certificates are on the server in `/etc/temuku/traefik`.

```sh
docker pull traefik:v3.8
cp -p /etc/temuku/traefik/acme.json /etc/temuku/traefik/acme.json.3.6
docker update --restart no temuku-proxy
docker stop temuku-proxy
docker rename temuku-proxy temuku-proxy-3.6
docker run -d --name temuku-proxy --restart unless-stopped --network temuku \
  -p 80:80 -p 443:443 -p 443:443/udp -p 127.0.0.1:8082:8082 \
  --security-opt no-new-privileges --cap-drop ALL --cap-add NET_BIND_SERVICE --log-opt max-size=10m --log-opt max-file=3 \
  -v /etc/temuku/traefik:/traefik traefik:v3.8 \
  --entrypoints.http.address=:80 --entrypoints.https.address=:443 --entrypoints.https.http3 \
  --entrypoints.traefik.address=:8082 --metrics.prometheus=true --metrics.prometheus.entrypoint=traefik \
  --metrics.prometheus.addrouterslabels=true --metrics.prometheus.addserviceslabels=false --metrics.prometheus.addentrypointslabels=false \
  --metrics.prometheus.buckets=0.01,0.025,0.05,0.1,0.25,0.5,1,2.5,5,10 \
  --providers.file.directory=/traefik/dynamic --providers.file.watch=true \
  --certificatesresolvers.letsencrypt.acme.httpchallenge=true --certificatesresolvers.letsencrypt.acme.httpchallenge.entrypoint=http \
  --certificatesresolvers.letsencrypt.acme.storage=/traefik/acme.json --global.sendanonymoususage=false --global.checknewversion=false
```

## Check

The deployer connects the new container to the networks of isolated projects within 5 seconds. Until then their sites answer `502`.

```sh
docker inspect -f '{{range $n, $_ := .NetworkSettings.Networks}}{{println $n}}{{end}}' PROXY
docker logs --since 5m PROXY 2>&1 | grep -E 'ERR|WRN'
curl -sI https://YOUR-DOMAIN | head -n 1
```

`PROXY` is `coolify-proxy` or `temuku-proxy`. The first command lists the proxy's own network and one `temuku-net-ID` per isolated project. Open each site once and look at **Domains** of an app: they stay ready. A warning about encoded characters or header aliases in the log is advice and stops nothing.

After a day without trouble, remove the copies and `temuku-proxy-3.6`. A copy of `acme.json` holds the private keys of your certificates.

## Way back

- Compose: `cp -p before-3.8/docker-compose.yml . && docker compose up -d`. Leave `acme.json` as it is; the copy is for a broken file only.
- Docker run: `docker rm -f temuku-proxy && docker rename temuku-proxy-3.6 temuku-proxy && docker update --restart unless-stopped temuku-proxy && docker start temuku-proxy`.

Then [check](#check) again.

## Metrics

Temuku shows requests, errors and response times of each app when Traefik counts them. The Traefik of the installer does so since 1.5.0. For another one, add these lines to `command`:

```yaml
      - '--entrypoints.traefik.address=:8082'
      - '--metrics.prometheus=true'
      - '--metrics.prometheus.entrypoint=traefik'
      - '--metrics.prometheus.addrouterslabels=true'
      - '--metrics.prometheus.addserviceslabels=false'
      - '--metrics.prometheus.addentrypointslabels=false'
      - '--metrics.prometheus.buckets=0.01,0.025,0.05,0.1,0.25,0.5,1,2.5,5,10'
```

And this one to `ports`, with the address in front:

```yaml
      - '127.0.0.1:8082:8082'
```

- Without `127.0.0.1` everybody on the internet can read the numbers, because Docker opens a published port past `ufw`.
- Apps on a Docker network of the proxy can still read them: names of apps and domains and how often they are asked, never a path, an address of a visitor or content.
- Count per router. Per service, Traefik also counts every retry of a request while an app restarts.
- Leave `api.insecure` off. On this entrypoint it would open the dashboard.

Then check that only this server answers, and run the install command of the deployer again. It finds the address and saves it as `TEMUKU_METRICS` in `/etc/temuku/deployer.env`.

```sh
curl -s http://127.0.0.1:8082/metrics | grep -c '^traefik_'
ss -ltn | grep 8082    # 127.0.0.1:8082 and nothing else
```
