import { Toaster as Sonner, type ToasterProps } from "sonner";

export function Toaster(props: ToasterProps) {
  return (
    <Sonner
      theme="dark"
      position="top-center"
      offset={{ top: 68 }}
      mobileOffset={{ top: 64 }}
      toastOptions={{
        classNames: {
          toast:
            "!bg-popover !border !border-[rgb(255_255_255/0.1)] !text-foreground !shadow-xl !shadow-black/40 !rounded-lg",
          description: "!text-muted-foreground",
        },
      }}
      {...props}
    />
  );
}
