#!/bin/sh
# Prueba del cortafuegos de lcr (ADR 0025) dentro de un contenedor desechable: monta con espacios
# de red una maqueta del PC (la red de los jobs en `lcr0`, la red de casa, internet y las IP del PC
# en casa y en Tailscale), mide qué alcanza un job sin las reglas y con ellas, y sale con error si
# algo no es lo esperado. Las reglas llegan en /rules.nft. No toca la red del PC de verdad.
set -eu
apk add --quiet --no-progress nftables iproute2 netcat-openbsd >/dev/null

pair() { # pair NS LOCAL_IF LOCAL_ADDR PEER_ADDR
    ip netns add "$1"
    ip link add "$2" type veth peer name eth0 netns "$1"
    ip addr add "$3/24" dev "$2"
    ip link set "$2" up
    ip -n "$1" addr add "$4/24" dev eth0
    ip -n "$1" link set eth0 up
    ip -n "$1" link set lo up
    ip -n "$1" route add default via "$3"
}
pair job lcr0 172.30.0.1 172.30.0.2
pair home homebr 192.168.77.1 192.168.77.2
pair internet wanbr 203.0.113.1 203.0.113.2
# Las IP del PC en casa y en Tailscale.
ip link add pcaddrs type dummy
ip addr add 192.168.1.132/32 dev pcaddrs
ip addr add 100.70.126.119/32 dev pcaddrs
ip link set pcaddrs up

listen() { # listen [NS] PORT
    if [ "$#" -eq 2 ]; then
        ip netns exec "$1" sh -c "while true; do nc -l -p $2 </dev/null >/dev/null 2>&1; done" &
    else
        sh -c "while true; do nc -l -p $1 </dev/null >/dev/null 2>&1; done" &
    fi
}
listen 47100
listen 3389
listen 8090
listen home 80
listen home 53
listen internet 443
sleep 1

failures=0
probe() { # probe EXPECTED HOST PORT WHAT
    if ip netns exec job nc -z -w 2 "$2" "$3" 2>/dev/null; then got=open; else got=closed; fi
    if [ "$got" = "$1" ]; then mark=ok; else mark=WRONG; failures=$((failures + 1)); fi
    printf '%-6s %-6s %-22s %s\n' "$mark" "$got" "$2:$3" "$4"
}

echo "== without the rules"
probe open 172.30.0.1 3389 "PC through the gateway (remote desktop)"
probe open 192.168.77.2 80 "home network (router)"
probe open 100.70.126.119 8090 "PC on its Tailscale address"

nft -f /rules.nft
# Cargarlas otra vez no duplica nada.
nft -f /rules.nft
rules=$(nft list table inet lcr | grep -c iifname)
[ "$rules" -eq 7 ] || { echo "WRONG: $rules rules after loading twice, expected 7"; failures=$((failures + 1)); }

echo "== with the rules"
probe open 172.30.0.1 47100 "results service"
probe open 203.0.113.2 443 "internet"
probe open 192.168.77.2 53 "DNS on the router"
probe closed 172.30.0.1 3389 "PC through the gateway (remote desktop)"
probe closed 192.168.1.132 3389 "PC on its home address"
probe closed 100.70.126.119 8090 "PC on its Tailscale address"
probe closed 192.168.77.2 80 "home network (router)"

echo "== $failures wrong"
[ "$failures" -eq 0 ]
