packer {
  required_version = ">= 1.14.0"
  required_plugins {
    amazon = {
      source  = "github.com/hashicorp/amazon"
      version = "= 1.8.4"
    }
    googlecompute = {
      source  = "github.com/hashicorp/googlecompute"
      version = "= 1.2.8"
    }
  }
}

variable "image_name" {
  type = string
}

variable "source_image" {
  type = string
}

variable "aws_region" {
  type    = string
  default = null
}

variable "aws_subnet_id" {
  type    = string
  default = null
}

variable "gcp_project" {
  type    = string
  default = null
}

variable "gcp_zone" {
  type    = string
  default = null
}

variable "gcp_subnetwork" {
  type    = string
  default = null
}

locals {
  opencode = jsondecode(file("${path.root}/opencode.json"))
}

source "amazon-ebs" "runner" {
  ami_name                                  = var.image_name
  instance_type                             = "t3.small"
  region                                    = var.aws_region
  source_ami                                = var.source_image
  ssh_username                              = "ubuntu"
  subnet_id                                 = var.aws_subnet_id
  temporary_security_group_source_public_ip = true
}

source "googlecompute" "runner" {
  project_id              = var.gcp_project
  zone                    = var.gcp_zone
  subnetwork              = var.gcp_subnetwork
  image_name              = var.image_name
  machine_type            = "e2-standard-2"
  source_image            = var.source_image
  source_image_project_id = ["ubuntu-os-cloud"]
  ssh_username            = "packer"
  use_iap                 = true
  use_internal_ip         = true
  omit_external_ip        = true
}

build {
  sources = ["source.amazon-ebs.runner", "source.googlecompute.runner"]

  provisioner "file" {
    source      = "${path.root}/opencode.LICENSE"
    destination = "/tmp/boxlite-opencode-LICENSE"
  }

  provisioner "shell" {
    script          = "${path.root}/install-opencode.sh"
    execute_command = "sudo -n env {{ .Vars }} /bin/bash '{{ .Path }}' && rm -f -- /tmp/boxlite-opencode-LICENSE"
    environment_vars = [
      "OPENCODE_VERSION=${local.opencode.version}",
      "OPENCODE_PLATFORM=${local.opencode.platform}",
      "OPENCODE_URL=${local.opencode.url}",
      "OPENCODE_ARCHIVE_SHA256=${local.opencode.archiveSha256}",
      "OPENCODE_EXECUTABLE_SHA256=${local.opencode.executableSha256}",
      "OPENCODE_LICENSE=/tmp/boxlite-opencode-LICENSE",
    ]
  }
}
