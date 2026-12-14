# Amoeba 1-Click VM images: DigitalOcean (Marketplace), Hetzner Cloud and
# Vultr snapshots, all from Ubuntu 24.04 with the same provisioning.
#
#   cd packaging/marketplace
#   packer init .
#   packer build -only=digitalocean.amoeba .   # or hcloud.amoeba, vultr.amoeba
#
# Tokens come from DIGITALOCEAN_TOKEN, HCLOUD_TOKEN and VULTR_API_KEY. See
# README.md in this directory.

packer {
  required_plugins {
    digitalocean = {
      version = ">= 1.4.0"
      source  = "github.com/digitalocean/digitalocean"
    }
    hcloud = {
      version = ">= 1.6.0"
      source  = "github.com/hetznercloud/hcloud"
    }
    vultr = {
      version = ">= 2.5.0"
      source  = "github.com/vultr/vultr"
    }
  }
}

variable "amoeba_version" {
  type        = string
  default     = "0.1"
  description = "Image tag of ghcr.io/dickyj-grc/amoeba pulled into the image (0.1 follows 0.1.x patches)."
}

variable "do_token" {
  type      = string
  default   = env("DIGITALOCEAN_TOKEN")
  sensitive = true
}

variable "do_region" {
  type    = string
  default = "nyc3"
}

# Build on the smallest disk: a snapshot only runs on sizes with at least the
# disk it was built on.
variable "do_size" {
  type    = string
  default = "s-1vcpu-1gb"
}

variable "hcloud_token" {
  type      = string
  default   = env("HCLOUD_TOKEN")
  sensitive = true
}

variable "hcloud_location" {
  type    = string
  default = "fsn1"
}

variable "hcloud_server_type" {
  type        = string
  default     = "cx22"
  description = "x86 type; an arm64 snapshot needs an arm64 type such as cax11."
}

variable "vultr_api_key" {
  type      = string
  default   = env("VULTR_API_KEY")
  sensitive = true
}

variable "vultr_region" {
  type    = string
  default = "ewr"
}

variable "vultr_plan" {
  type    = string
  default = "vc2-1c-1gb"
}

variable "vultr_os_id" {
  type        = number
  default     = 2284
  description = "Ubuntu 24.04 LTS x64; check with `vultr-cli os list`."
}

locals {
  image_name = "amoeba-${var.amoeba_version}-${formatdate("YYYYMMDD-hhmm", timestamp())}"
  # Uploaded files, relative to this template.
  repo = "${path.root}/../.."
}

source "digitalocean" "amoeba" {
  api_token     = var.do_token
  image         = "ubuntu-24-04-x64"
  region        = var.do_region
  size          = var.do_size
  ssh_username  = "root"
  snapshot_name = local.image_name
  # No DigitalOcean agent in the image: the Marketplace validator fails one
  # with /opt/digitalocean. The droplet agent is installed unless this is
  # false; monitoring (the metrics agent) is off by default, set to be explicit.
  droplet_agent = false
  monitoring    = false
}

source "hcloud" "amoeba" {
  token         = var.hcloud_token
  image         = "ubuntu-24.04"
  location      = var.hcloud_location
  server_type   = var.hcloud_server_type
  ssh_username  = "root"
  snapshot_name = local.image_name
  snapshot_labels = {
    app     = "amoeba"
    version = var.amoeba_version
  }
}

source "vultr" "amoeba" {
  api_key              = var.vultr_api_key
  os_id                = var.vultr_os_id
  plan_id              = var.vultr_plan
  region_id            = var.vultr_region
  snapshot_description = local.image_name
  ssh_username         = "root"
  state_timeout        = "30m"
}

build {
  sources = [
    "source.digitalocean.amoeba",
    "source.hcloud.amoeba",
    "source.vultr.amoeba",
  ]

  provisioner "shell" {
    inline = ["mkdir -p /tmp/amoeba /var/lib/cloud/scripts/per-instance /etc/update-motd.d"]
  }

  # The same installer users run, and this checkout's quick-start compose file.
  provisioner "file" {
    source      = "${local.repo}/scripts/install.sh"
    destination = "/tmp/amoeba/install.sh"
  }

  provisioner "file" {
    source      = "${local.repo}/docker-compose.quickstart.yml"
    destination = "/tmp/amoeba/docker-compose.yml"
  }

  provisioner "file" {
    source      = "${path.root}/files/var/lib/cloud/scripts/per-instance/001_amoeba"
    destination = "/var/lib/cloud/scripts/per-instance/001_amoeba"
  }

  provisioner "file" {
    source      = "${path.root}/files/etc/update-motd.d/99-one-click"
    destination = "/etc/update-motd.d/99-one-click"
  }

  provisioner "shell" {
    environment_vars = [
      "AMOEBA_VERSION=${var.amoeba_version}",
      "DEBIAN_FRONTEND=noninteractive",
    ]
    scripts = [
      "${path.root}/scripts/provision.sh",
      "${path.root}/scripts/cleanup.sh",
    ]
  }

  # Check what the snapshot will hold, on every provider. Failures stop the
  # build.
  provisioner "file" {
    source      = "${path.root}/img_check.py"
    destination = "/root/img_check.py"
  }

  provisioner "shell" {
    inline = [
      "status=0; python3 /root/img_check.py || status=$?; rm -f /root/img_check.py; exit $status",
    ]
  }

  # DigitalOcean only, after img_check.py: DigitalOcean's own validator, pinned
  # and checksummed in vendor/marketplace-partners. Any failure or warning
  # stops the build.
  provisioner "file" {
    only        = ["digitalocean.amoeba"]
    source      = "${path.root}/vendor/marketplace-partners"
    destination = "/root"
  }

  provisioner "file" {
    only        = ["digitalocean.amoeba"]
    source      = "${path.root}/scripts/do-img-check.sh"
    destination = "/root/do-img-check.sh"
  }

  provisioner "shell" {
    only = ["digitalocean.amoeba"]
    inline = [
      "status=0; bash /root/do-img-check.sh /root/marketplace-partners || status=$?; rm -rf /root/do-img-check.sh /root/marketplace-partners; exit $status",
    ]
  }

  post-processor "manifest" {
    output     = "${path.root}/manifest.json"
    strip_path = true
  }
}
