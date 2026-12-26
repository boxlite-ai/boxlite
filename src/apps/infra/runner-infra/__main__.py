"""Runner identity, artifact access, durable snapshots and a versioned template."""
import os
import re
import pulumi
import pulumi_gcp as gcp
from infra.isolation import check_disk, require_bucket
from infra.shared import (
    cfg, env, generation, member, namespace, options, prerequisite, project, protected, publish,
    region, shared_project, workload_account,
)

net = prerequisite("network")
version = cfg.require("templateVersion")
bucket = os.environ["CP_RELEASE_BUCKET"]
if shared_project:
    require_bucket(bucket)
    runner_email = f"{namespace}-runner@{project}.iam.gserviceaccount.com"
else:
    runner = gcp.serviceaccount.Account("runner", account_id=f"{namespace}-runner", opts=protected)
    runner_member = pulumi.Output.concat("serviceAccount:", runner.email)
    autoscaler = workload_account("autoscaler-next")
    for key, principal in (("scaler", autoscaler), ("runner", runner_member)):
        gcp.storage.BucketIAMMember(f"{key}-artifacts", bucket=bucket,
                                    role="roles/storage.objectViewer", member=principal, opts=options)

    # This environment has its own project. No principal gets project ownership
    # or blanket compute administration. CD can target OS Config, not create VMs.
    permissions = [
        "compute.instances.create", "compute.instances.delete", "compute.instances.get",
        "compute.instances.list", "compute.instances.setLabels", "compute.instances.setMetadata",
        "compute.instances.setServiceAccount", "compute.instances.setTags",
        "compute.disks.create", "compute.disks.use", "compute.disks.get",
        "compute.disks.list", "compute.disks.resize", "compute.diskTypes.get",
        "compute.images.get", "compute.images.useReadOnly", "compute.instanceTemplates.get",
        "compute.instanceTemplates.useReadOnly", "compute.machineTypes.get",
        "compute.networks.get", "compute.subnetworks.get", "compute.subnetworks.use",
        "compute.projects.get", "compute.regions.get", "compute.zones.get",
        "compute.globalOperations.list", "compute.regionOperations.get", "compute.regionOperations.list",
        "compute.zoneOperations.get", "compute.zoneOperations.list", "monitoring.timeSeries.list",
        "cloudquotas.quotas.get", "resourcemanager.projects.get",
    ]
    role = gcp.projects.IAMCustomRole("scaler", role_id=f"cp_{env}_scaler",
                                      title=f"Control plane {env} host management",
                                      permissions=permissions, opts=options)
    member("scaler", role.name, autoscaler)
    gcp.serviceaccount.IAMMember("attach-runner", service_account_id=runner.name,
                                 role="roles/iam.serviceAccountUser", member=autoscaler, opts=options)
    release = f"serviceAccount:{namespace}-release@{project}.iam.gserviceaccount.com"
    member("os-config-release", "roles/osconfig.osPolicyAssignmentAdmin", release)
    member("inventory-release", "roles/compute.viewer", release)
    runner_email = runner.email

snapshot_name = (f"{namespace}-{project}" if shared_project else f"{project}-{namespace}") + "-snapshots"
snapshots = gcp.storage.Bucket("snapshots", name=snapshot_name,
                                location=region, uniform_bucket_level_access=True,
                                public_access_prevention="enforced", force_destroy=False, opts=protected)
if not shared_project:
    gcp.storage.BucketIAMMember("runner-snapshots", bucket=snapshots.name,
                                role="roles/storage.objectUser", member=runner_member, opts=options)


def disk(boot):
    image = os.environ["CP_SYSTEM_IMAGE" if boot else "CP_DATA_IMAGE"]
    if not re.fullmatch(r"projects/[a-z0-9-]+/global/images/[a-z0-9-]+", image):
        raise ValueError("immutable image path required")
    if shared_project:
        check_disk(bucket, image)
    return {"boot": boot, "auto_delete": boot, "device_name": "boot" if boot else "data",
            "source_image": image, "disk_type": "hyperdisk-balanced",
            "disk_size_gb": 100 if boot else 640, "interface": "NVME",
            "provisioned_iops": 3000 if boot else 3600,
            "provisioned_throughput": 140 if boot else 290}


startup = "#!/bin/sh\nexec systemctl start runner-next"
if generation and shared_project and cfg.get_bool("mockFirstBoot"):
    from infra.rehearsal import first_boot
    startup = first_boot(project, bucket)


template = gcp.compute.InstanceTemplate(
    f"runner-{version}", name=f"{namespace}-runner-{version}", region=region,
    machine_type=cfg.require("defaultMachine"), tags=[f"{namespace}-runner"],
    advanced_machine_features={"enable_nested_virtualization": True},
    disks=[disk(True), disk(False)],
    network_interfaces=[{"network": net["network_id"], "subnetwork": net["subnet_id"]}],
    service_account={"email": runner_email, "scopes": ["cloud-platform"]},
    metadata={"enable-osconfig": "TRUE", "enable-oslogin": "TRUE",
              "block-project-ssh-keys": "TRUE", "startup-script": startup},
    shielded_instance_config={"enable_vtpm": True, "enable_integrity_monitoring": True},
    opts=protected)
publish(template=template.name, template_version=version, bucket=bucket, snapshot_bucket=snapshots.name)
