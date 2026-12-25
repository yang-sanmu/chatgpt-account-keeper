import { Page, PageHeader, PageBody } from "@/components/layout/page";
import { ProxiesSection } from "./proxies-section";

export function ProxiesPage() {
  return (
    <Page>
      <PageHeader
        title="代理节点"
        description="管理供所有工具复用的代理节点池、订阅来源与自定义出口"
      />
      <PageBody className="pb-20 space-y-8">
        <ProxiesSection />
      </PageBody>
    </Page>
  );
}
