# Local build of the app development image.
#
#   REPO=$PWD VENDOR_DIR=/path/to/dir/holding/basis-ui-0.1.0.tgz TAG=adb-apps-dashboard-dev:test \
#     docker buildx bake -f examples/apps-dashboard/docker-bake.hcl --load dev
#
# scripts/template-check.sh runs exactly this, on a bounded docker-container builder.

variable "REPO" {
  default = "."
}

variable "VENDOR_DIR" {
  default = ""
}

variable "TAG" {
  default = "adb-apps-dashboard-dev:test"
}

target "dev" {
  context    = "${REPO}/examples/apps-dashboard"
  dockerfile = "Dockerfile"
  contexts = {
    template = "${REPO}/templates/dashboard"
    vendor   = "${VENDOR_DIR}"
  }
  tags = ["${TAG}"]
}
