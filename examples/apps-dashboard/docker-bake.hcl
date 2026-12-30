# Local build of the two images of the dashboard template: `dev` previews, checks and builds an app; `runtime` is what
# every released app runs on.
#
#   REPO=$PWD VENDOR_DIR=/path/to/dir/holding/basis-ui-0.1.0.tgz TAG=perch-apps-dashboard-dev:test \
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
  default = "perch-apps-dashboard-dev:test"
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

variable "RUNTIME_TAG" {
  default = "perch-apps-dashboard-runtime:test"
}

target "runtime" {
  context    = "${REPO}/examples/apps-dashboard"
  dockerfile = "runtime.Dockerfile"
  contexts = {
    template = "${REPO}/templates/dashboard"
  }
  tags = ["${RUNTIME_TAG}"]
}
