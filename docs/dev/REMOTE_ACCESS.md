# Use LMForge from other machines

By default the daemon answers only on its own machine. This guide opens it to others and, where the network is not
yours alone, encrypts the way there. The rules behind it are in the [HTTP contract](../contracts/http-auth.md).

| You want | Use | Encrypted |
|---|---|---|
| Your machines on a home or office network you trust | [the network directly](#1-the-network-directly) | no |
| The same with encryption, or a network you share with others | [https](#2-https) | yes |
| Your own devices, also from outside | [a tunnel](#3-a-tunnel-wireguard-or-a-tailnet) | yes |
| A name with a certificate that browsers accept, for several people | [a reverse proxy](#4-a-reverse-proxy) | yes |

Without encryption, everyone on the network path can read the key and the chats. Do not forward port 11430 from the
internet; port 11443 only with keys and `trusted_networks = []`.

Once the engine can be reached, [add it in the desktop app](#add-the-engine-in-the-desktop-app).

All settings below go into `config.toml` (`~/.lmforge/config.toml`) on the daemon's machine and take effect after a
restart. Create keys with `openssl rand -hex 32`.

## 1. The network directly

```toml
bind_address = "0.0.0.0"
api_key = "…"
admin_key = "…"      # optional: then api_key only runs models
```

Open port 11430 in the firewall for your network only, for example with `ufw`:

```bash
sudo ufw allow from 192.168.1.0/24 to any port 11430 proto tcp
```

What others may do:

| Client | Runs models, reads state | Changes settings, pulls or deletes models, reads logs |
|---|---|---|
| On the daemon's machine | without a key | without a key |
| In a private network (`10.…`, `172.16.…` to `172.31.…`, `192.168.…`) | without a key | with the admin key |
| Anywhere else | with a key | with the admin key |

To ask for a key on the private network too, set `trusted_networks = ["127.0.0.0/8", "::1/128"]`.

## 2. https

```toml
api_key = "…"
admin_key = "…"      # optional: then api_key only runs models

[tls]
enabled = true
```

`bind_address` stays at its default, `127.0.0.1`: programs on the engine's machine keep using plain `http`, and everyone else
gets `https` only. Open port 11443 in the firewall and restart, then let the engine tell how to reach it:

```console
$ lmforge service restart
$ lmforge tls
Addresses:
  https://192.168.1.20:11443
Certificate:
  /home/me/.lmforge/tls/cert.pem
SHA-256 fingerprint, to compare with the one the desktop app shows:
  D1:DA:19:98:20:AD:4E:30:…
```

LMForge makes the certificate at the first start. No authority vouches for it, so each client has to get to know it once:

- **Desktop app:** [add the engine](#add-the-engine-in-the-desktop-app): choose it under **Find engines on this network**, or enter
  the `https` address. **Test connection** shows the
  fingerprint of the certificate. If it is the one `lmforge tls` shows, click **Trust this certificate**. From then on the app
  accepts no other certificate for this engine.
- **Other programs:** copy the certificate file, which is not secret, and name it to them: `curl --cacert cert.pem …`,
  `NODE_EXTRA_CA_CERTS=cert.pem`, `SSL_CERT_FILE=cert.pem` for the OpenAI client in Python. The addresses in it are those the
  machine had when the certificate was made; after a change of address run `lmforge tls --renew`.
- **Browsers** warn about such a certificate. For the dashboard on other machines use a certificate they know, with your own
  files here or with a [reverse proxy](#4-a-reverse-proxy).

Who may do what is the same as in section 1. To use your own certificate:

```toml
[tls]
enabled = true
cert_file = "/etc/ssl/engine.pem"      # with the intermediate certificates
key_file = "/etc/ssl/private/engine.key"
```

The files are read when the daemon starts, so restart it after a renewal. A public name also goes into `allowed_hosts` if
clients without a key use it.

`lmforge tls --renew` makes a new certificate. The app then says that it is not the one you trusted, and asks you to compare
again.

## 3. A tunnel (WireGuard or a tailnet)

The tunnel encrypts and decides which devices get in; LMForge needs no certificate. This example uses WireGuard with
the daemon at `10.8.0.1`. Once the tunnel works, set `bind_address` and the keys as in section 1, and open the port on
the tunnel only:

```bash
sudo ufw allow 51820/udp                                     # WireGuard itself
sudo ufw allow in on wg0 to any port 11430 proto tcp         # LMForge, through the tunnel only
```

The address for clients is `http://10.8.0.1:11430`.

- Keep `bind_address = "0.0.0.0"` and let the firewall choose the interface. Bound to the tunnel's address alone, the
  daemon could not be reached by `lmforge` commands on its own machine.
- **Tailnets** such as Tailscale use addresses from `100.64.0.0/10`. These are not in `trusted_networks`, so every client
  needs a key, or you add the range:

  ```toml
  trusted_networks = ["127.0.0.0/8", "::1/128", "100.64.0.0/10"]
  ```

- A daemon reached by a DNS name, such as `gpu.example.ts.net`, needs that name in `allowed_hosts` for clients without
  a key. Clients that send a key may use any name.

## 4. A reverse proxy

The proxy runs on the daemon's machine, takes the `https` requests, and passes them on over loopback. The daemon stays
invisible to the network.

> **Set `trusted_networks = []` here.** To the daemon, every request from the proxy comes from its own machine. It asks for
> a key anyway when a header shows that a proxy is in between, as Caddy, Traefik and Apache do. nginx and HAProxy add none
> unless told to, and then whoever reaches the proxy could change the daemon without a key.

`config.toml`:

```toml
bind_address = "127.0.0.1"
trusted_networks = []        # nobody gets in without a key
api_key = "…"
admin_key = "…"
```

`Caddyfile`, for [Caddy](https://caddyserver.com) 2:

```
engine.home.arpa {
    tls internal
    reverse_proxy 127.0.0.1:11430
}
```

Streaming works without further settings. `allowed_hosts` and `cors_allowed_origins` can stay empty: every request has a
key, and the dashboard comes from the same address.

**nginx** needs more than `proxy_pass`:

```nginx
server {
    listen 443 ssl;
    server_name engine.home.arpa;
    ssl_certificate     /etc/nginx/engine.crt;
    ssl_certificate_key /etc/nginx/engine.key;
    client_max_body_size 32m;                       # images; the default is 1 MB

    location / {
        proxy_pass http://127.0.0.1:11430;
        proxy_set_header Host $http_host;           # else changes made in the dashboard are refused
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_buffering off;                        # answers appear as they are written
        proxy_read_timeout 600s;                    # the first request waits until the model is loaded
    }
}
```

Apache replaces the host name too; `ProxyPreserveHost On` keeps it.

**Certificate.** With `tls internal` Caddy is its own certificate authority, and each client has to trust it. For a
public domain that points to the machine, leave the line out; Caddy then gets a certificate that every client knows.

1. Take `root.crt` from the proxy's machine. It is not secret; the key next to it is.
   - Caddy as a Linux service: `/var/lib/caddy/.local/share/caddy/pki/authorities/local/root.crt`
   - Caddy in a container: `/data/caddy/pki/authorities/local/root.crt`
2. Install it on each client:
   - Debian, Ubuntu: `sudo cp root.crt /usr/local/share/ca-certificates/caddy.crt && sudo update-ca-certificates`
   - macOS: `sudo security add-trusted-cert -d -r trustRoot -k /Library/Keychains/System.keychain root.crt`
   - Windows, as administrator: `Import-Certificate -FilePath root.crt -CertStoreLocation Cert:\LocalMachine\Root`
3. Restart the LMForge app. It uses the certificates of the operating system. Other programs may have a list of their
   own, for example Python's `requests`.

**What changes on the daemon's machine.** Programs there need a key now, as everyone else does. `lmforge` commands take
it from `config.toml`; the desktop app asks for it once.

## Add the engine in the desktop app

First set up the engine's machine as in one of the sections above. For a network at home: `bind_address`, a key, a restart, and
the open port. `lmforge status` there shows that it runs again:

```bash
lmforge service restart                    # or: lmforge stop && lmforge start
```

Then, in the desktop app on your own computer:

<img src="../assets/remote-engine-menu.png" width="258" alt="The menu above the button under Select engine: This computer, gpu-box, and Manage engines…" />

1. At the bottom of the sidebar, click the button under **Select engine**, then **Manage engines…**.
2. Click **Add an engine…**. If the engine is on the same network and uses [https](#2-https), click **Find engines on this
   network** and choose it; that fills in address and name. Otherwise fill in the form yourself:

   | Field | Enter |
   |---|---|
   | Address | the IP address, such as `192.168.1.20`; the port is 11430 unless you add another. For `https`, the address that `lmforge tls` shows, such as `https://192.168.1.20:11443`, or that of the proxy: `https://engine.home.arpa` |
   | Name | what the app shows. Optional |
   | Key | `admin_key` to manage the engine, `api_key` to run models only. If the engine has no `admin_key`, `api_key` does both. Empty if you only run models on a network the engine trusts |

3. Click **Test connection**. It says whether the address works and what the key allows.
4. Click **Save**, then **Use** beside the new engine. The app loads again and shows that engine's models, chats, logs and
   settings. The label beside **Select engine** changes from *local* to *remote*.

<img src="../assets/remote-engine-form.png" width="620" alt="The form Add an engine with address, name and key, and the result of a connection test" />

What **Test connection** can say:

| Answer | What to do |
|---|---|
| Works. … you can run models and manage the engine | nothing |
| Works. … managing the engine takes its admin key | enter `admin_key` if you want to change settings or pull models from here |
| Works. … you can run models without a key, but managing the engine takes one | the same, with `admin_key`, or `api_key` if there is no admin key |
| It needs a key | enter `api_key` or `admin_key` from the `config.toml` on its machine |
| It did not accept the key | compare the key with `config.toml`; after a change there, restart the engine |
| This computer does not trust its certificate | compare the fingerprint below the answer with `lmforge tls` on the engine's machine, and click **Trust this certificate** if it is the same. For a proxy, see [When it does not work](#when-it-does-not-work) |
| This is not the certificate you trusted before | somebody ran `lmforge tls --renew` there, or another machine answers. Compare again |
| Nothing answers at this address | see [When it does not work](#when-it-does-not-work) |
| It does not know this host name | use the IP address, enter a key, or add the name to `allowed_hosts` |

Good to know:

- To go back, choose **This computer** in the same menu. The choice is kept when the app closes.
- Starting, stopping and restarting work only for the engine on your own computer.
- **Edit** changes the address, the name or the key; an empty key field keeps the saved key. **Remove** also deletes the
  key from the key store.
- Each computer has its own list. Browsers do not need it: open `http://192.168.1.20:11430/ui/`.

## Check it

From another machine:

```bash
curl https://engine.home.arpa/health                        # {"status":"ok", …}
curl https://engine.home.arpa/lf/logs/list                  # must be refused: 401
curl -H "Authorization: Bearer $ADMIN_KEY" https://engine.home.arpa/lf/logs/list
```

The second line matters most. If it shows a list of logs, the daemon takes the proxy for a local program: see the box in
section 4.

Then connect a client:

- **Desktop app:** [add the engine](#add-the-engine-in-the-desktop-app).
- **Browser:** `https://engine.home.arpa/ui/`. It asks for the key and forgets it after a reload.
- **OpenAI clients:** base URL `https://engine.home.arpa/v1`, with `api_key` as the API key.

## When it does not work

| What you see | Reason | Fix |
|---|---|---|
| Nothing answers | the daemon listens on loopback only, or the firewall blocks the port | `bind_address` or `[tls]`, firewall; on macOS, allow the app to find devices on the local network |
| The certificate is not trusted | the client does not know Caddy's authority, or the address has another name than the Caddyfile | install `root.crt`; use the name from the Caddyfile |
| The search finds nothing | the engine has no `[tls]` or `announce = false`, is in another subnet, behind a tunnel or in a container, or a firewall blocks multicast DNS (UDP 5353) | enter the address |
| macOS on the engine's machine: works there, but others get no answer | the firewall waits for your permission | allow `lmforge` in System Settings → Network → Firewall |
| HTTP 502, "does not reach the engine" | the proxy runs, the daemon does not | `lmforge status` on its machine |
| 401 `missing_or_invalid_api_key` | no key, or a wrong one, from an address that is not trusted or through a proxy | send `api_key` or `admin_key` |
| 401 `management_key_required`, 403 `admin_key_required` | the request changes the daemon or reads its logs | send `admin_key`; without one, `api_key` |
| 403 `host_not_allowed` | a DNS name the daemon does not know, from a client without a key | send a key, or add the name to `allowed_hosts` |
| 403 `origin_not_allowed` | a web app on another address calls the daemon | add its origin to `cors_allowed_origins` |
| 403 `origin_not_allowed` from the daemon's own dashboard | the proxy replaces the host name | nginx: `proxy_set_header Host $http_host`; Apache: `ProxyPreserveHost On` |
| 403 `loopback_only` | the daemon can be stopped only from its own machine, and not through a proxy | `lmforge stop` there |
