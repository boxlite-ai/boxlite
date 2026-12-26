"""Dedicated VPC and private DNS. No shared ingress or existing VPC adoption."""
import pulumi_gcp as gcp
from infra.shared import cfg, env, generation, namespace, region, protected, options, publish

base = cfg.require_int("octet")
cidr = f"10.{base}.0.0/16"
pods = f"10.{base+1}.0.0/16"
network = gcp.compute.Network("network", name=namespace,
                              auto_create_subnetworks=False, routing_mode="REGIONAL", opts=protected,
                              **({"description": f"cpctrl/{generation}"} if generation else {}))
subnet = gcp.compute.Subnetwork("subnet", name=namespace, network=network.id,
                               region=region, ip_cidr_range=cidr, private_ip_google_access=True,
                               secondary_ip_ranges=[
                                   {"range_name": "pods", "ip_cidr_range": pods},
                                   {"range_name": "services", "ip_cidr_range": f"10.{base+2}.0.0/20"},
                               ], opts=protected)
psc = gcp.compute.Subnetwork("psc", name=f"{namespace}-psc", network=network.id,
                            region=region, ip_cidr_range=f"10.{base+3}.0.0/24", opts=protected)
router = gcp.compute.Router("router", name=namespace, region=region,
                            network=network.id, opts=options)
gcp.compute.RouterNat("nat", name=namespace, router=router.name, region=region,
                      nat_ip_allocate_option="AUTO_ONLY",
                      source_subnetwork_ip_ranges_to_nat="LIST_OF_SUBNETWORKS",
                      subnetworks=[{"name": subnet.id, "source_ip_ranges_to_nats": ["ALL_IP_RANGES"]}],
                      opts=options)
private = gcp.compute.GlobalAddress("services", name=f"{namespace}-services",
                                    address_type="INTERNAL", purpose="VPC_PEERING",
                                    prefix_length=16, network=network.id, opts=protected)
gcp.servicenetworking.Connection("private-services", network=network.id,
                                  service="servicenetworking.googleapis.com",
                                  reserved_peering_ranges=[private.name], opts=protected)
gcp.compute.Firewall("runner-rpc", name=f"{namespace}-runner-rpc", network=network.id,
                     source_ranges=[pods], target_tags=[f"{namespace}-runner"],
                     allows=[{"protocol": "tcp", "ports": [str(cfg.get_int("rpcPort") or 50051)]}],
                     opts=options)
gcp.compute.Firewall("nfs", name=f"{namespace}-nfs", network=network.id,
                     direction="EGRESS", destination_ranges=[f"10.{base+4}.0.0/16"],
                     target_tags=[f"{namespace}-runner"],
                     allows=[{"protocol": "tcp", "ports": ["2049"]}], opts=options)
dns = gcp.dns.ManagedZone("private-zone", name=namespace, dns_name=f"{env}.internal.",
                          visibility="private",
                          private_visibility_config={"networks": [{"network_url": network.id}]},
                          opts=protected)
publish(network=network.name, network_id=network.id, subnet=subnet.name, subnet_id=subnet.id,
        private_dns=dns.name, psc_subnet_id=psc.id, cidr=cidr, pod_cidr=pods)
