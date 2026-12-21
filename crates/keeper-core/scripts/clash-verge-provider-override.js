function main(config) {
  config["proxy-providers"] = config["proxy-providers"] || {};
  config["proxy-providers"]["My-VPS"] = {
    type: "file",
    path: "./providers/my-vps.yaml",
    "health-check": {
      enable: true,
      url: "https://www.gstatic.com/generate_204",
      interval: 300
    }
  };

  if (Array.isArray(config["proxy-groups"])) {
    config["proxy-groups"] = config["proxy-groups"].map((group) => {
      if (group.type === "select") {
        const existing = Array.isArray(group.proxies) ? group.proxies : [];
        if (existing[0] === "DIRECT" || existing[0] === "REJECT") {
          return group;
        }
        const useList = Array.isArray(group.use) ? group.use : [];
        if (!useList.includes("My-VPS")) {
          group.use = [...useList, "My-VPS"];
        }
      }
      return group;
    });
  }

  return config;
}
