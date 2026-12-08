#!/bin/sh
# Kubernetes in a Portal container: a single-node k3s cluster, driven with
# kubectl from the Mac. Needs kubectl, the `docker` image and internet access
# for the pulls. Takes a few minutes. Only DOCKER_HOST and KUBECONFIG for
# this script are set; your Docker contexts and kubeconfig are not touched.
cd "$(dirname "$0")/.."
. scripts/test-home.sh
P="$PWD/target/release/portal"
fails=0
check() { # check <name> <expected> <actual>
  if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: expected '$2', got '$3'"; fails=$((fails + 1)); fi
}
work=$(mktemp -d)
export KUBECONFIG="$work/kubeconfig"
eval "$($P docker up)"
docker rm -f portal-smoke-k3s >/dev/null 2>&1

docker run -d --name portal-smoke-k3s --privileged -p 16443:6443 -m 4g --cpus 4 \
  rancher/k3s:v1.31.4-k3s1 server --tls-san 127.0.0.1 --disable traefik >/dev/null 2>&1
ready() { for _ in $(seq 90); do kubectl get nodes 2>/dev/null | grep -q " Ready" && return 0; sleep 2; done; return 1; }
for _ in $(seq 60); do docker exec portal-smoke-k3s test -s /etc/rancher/k3s/k3s.yaml 2>/dev/null && break; sleep 1; done
docker exec portal-smoke-k3s cat /etc/rancher/k3s/k3s.yaml 2>/dev/null | sed 's/127.0.0.1:6443/127.0.0.1:16443/' > "$KUBECONFIG"
ready; check "the node becomes Ready" 0 $?

cat > "$work/app.yaml" <<'YAML'
apiVersion: apps/v1
kind: Deployment
metadata: { name: web }
spec:
  replicas: 3
  selector: { matchLabels: { app: web } }
  template:
    metadata: { labels: { app: web } }
    spec:
      containers:
        - name: web
          image: nginx:alpine
          ports: [{ containerPort: 80 }]
          readinessProbe: { httpGet: { path: /, port: 80 } }
          volumeMounts: [{ name: page, mountPath: /usr/share/nginx/html }]
      volumes: [{ name: page, configMap: { name: page } }]
---
apiVersion: v1
kind: ConfigMap
metadata: { name: page }
data: { index.html: "hello from kubernetes\n" }
---
apiVersion: v1
kind: Service
metadata: { name: web }
spec: { selector: { app: web }, ports: [{ port: 80 }] }
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata: { name: data }
spec: { accessModes: [ReadWriteOnce], resources: { requests: { storage: 100Mi } } }
---
apiVersion: batch/v1
kind: Job
metadata: { name: client }
spec:
  template:
    spec:
      restartPolicy: OnFailure
      containers:
        - name: c
          image: busybox:1.37
          command: [sh, -c, "wget -qO- http://web > /data/out && cat /data/out && wget -qO- -T 10 https://example.com 2>/dev/null | grep -c 'Example Domain'"]
          volumeMounts: [{ name: data, mountPath: /data }]
      volumes: [{ name: data, persistentVolumeClaim: { claimName: data } }]
YAML
kubectl apply -f "$work/app.yaml" >/dev/null 2>&1
kubectl rollout status deploy/web --timeout=180s >/dev/null 2>&1; check "a 3-replica deployment rolls out" 0 $?
kubectl wait --for=condition=complete job/client --timeout=180s >/dev/null 2>&1; check "a job completes" 0 $?
check "pods reach a service by name, a claimed volume, and the internet" "hello from kubernetes 1" "$(kubectl logs job/client 2>/dev/null | tr '\n' ' ' | sed 's/ $//')"
check "the volume claim is bound" "Bound" "$(kubectl get pvc data --no-headers 2>/dev/null | awk '{ print $2 }')"
kubectl port-forward svc/web 18473:80 >/dev/null 2>&1 &
forward=$!
sleep 4
check "kubectl port-forward reaches the service from the Mac" "hello from kubernetes" "$(curl -s -m 5 http://127.0.0.1:18473/)"
kill $forward 2>/dev/null; wait $forward 2>/dev/null

# The cluster lives on the container's disk, so it survives a stop.
docker stop -t 20 portal-smoke-k3s >/dev/null 2>&1
docker start portal-smoke-k3s >/dev/null 2>&1
ready; check "the node is Ready again after stop and start" 0 $?
kubectl rollout status deploy/web --timeout=180s >/dev/null 2>&1; check "the deployment is still there and rolls out" 0 $?

docker rm -f portal-smoke-k3s >/dev/null 2>&1
rm -rf "$work"
$P docker down
echo
[ "$fails" = 0 ] && echo "all passed" || echo "$fails failed"
exit "$fails"
