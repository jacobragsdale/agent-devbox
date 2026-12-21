# Local build of the app development image, with the base image built in the same session and never tagged.
#
#   REPO=$PWD VENDOR_DIR=/path/to/dir/holding/basis-ui-0.1.0.tgz TAG=adb-apps-dashboard-dev:test \
#     docker buildx bake -f examples/apps-dashboard/docker-bake.hcl --load dev
#
# scripts/template-check.sh runs exactly this, on a bounded docker-container builder. At work the base image comes
# from the registry instead: build examples/apps-dashboard with BASE_IMAGE set and the same `template` and `vendor`
# contexts.

variable "REPO" {
  default = "."
}

variable "VENDOR_DIR" {
  default = ""
}

variable "TAG" {
  default = "adb-apps-dashboard-dev:test"
}

target "base" {
  context    = "${REPO}/base-image"
  dockerfile = "Dockerfile"
}

target "dev" {
  context    = "${REPO}/examples/apps-dashboard"
  dockerfile = "Dockerfile"
  contexts = {
    adb-base = "target:base"
    template = "${REPO}/templates/dashboard"
    vendor   = "${VENDOR_DIR}"
  }
  args = {
    BASE_IMAGE = "adb-base"
  }
  tags = ["${TAG}"]
}
