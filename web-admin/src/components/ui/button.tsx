import * as React from "react"
import { cva, type VariantProps } from "class-variance-authority"
import { Button as GlassButton } from "glisse"
import { Slot } from "radix-ui"

import { cn } from "@/lib/utils"

const buttonVariants = cva(
  "inline-flex shrink-0 items-center justify-center gap-2 rounded-lg border border-transparent text-sm font-medium whitespace-nowrap transition-colors motion-reduce:transition-none outline-none focus-visible:border-ring focus-visible:ring-[3px] focus-visible:ring-ring/50 enabled:cursor-pointer disabled:opacity-50 aria-invalid:border-destructive aria-invalid:ring-destructive/20 dark:aria-invalid:ring-destructive/40 [&_svg]:pointer-events-none [&_svg]:shrink-0 [&_svg:not([class*='size-'])]:size-4",
  {
    variants: {
      variant: {
        default: "admin-button-primary",
        destructive:
          "border-(--control-danger) bg-(--control-danger) text-white not-disabled:hover:bg-(--control-danger-hover) focus-visible:ring-destructive/30",
        outline: "admin-button-neutral",
        secondary: "admin-button-neutral",
        ghost:
          "text-muted-foreground not-disabled:hover:bg-(--control-hover) not-disabled:hover:text-foreground",
        choice: "admin-choice",
        link: "text-primary underline-offset-4 hover:underline",
      },
      size: {
        default: "h-9 px-4 py-2 has-[>svg]:px-3",
        xs: "h-6 gap-1 rounded-sm px-2 text-xs has-[>svg]:px-1.5 [&_svg:not([class*='size-'])]:size-3",
        sm: "h-8 gap-1.5 px-3 has-[>svg]:px-2.5",
        lg: "h-10 px-6 has-[>svg]:px-4",
        icon: "size-9",
        "icon-xs": "size-6 rounded-sm [&_svg:not([class*='size-'])]:size-3",
        "icon-sm": "size-8",
        "icon-lg": "size-10",
      },
    },
    defaultVariants: {
      variant: "default",
      size: "default",
    },
  }
)

function Button({
  className,
  variant = "default",
  size = "default",
  asChild = false,
  type,
  ...props
}: React.ComponentProps<"button"> &
  VariantProps<typeof buttonVariants> & {
    asChild?: boolean
  }) {
  // Keep links, filter buttons and compact row actions on their native elements.
  // Glisse handles standalone actions, including the buttons inside forms.
  if (!asChild && (size === "default" || size === "sm" || size === "lg") &&
      (variant === "default" || variant === "outline" || variant === "secondary" || variant === "destructive")) {
    return (
      <GlassButton
        data-slot="button"
        data-admin-size={size}
        data-glisse-refraction="off"
        className={cn("admin-glass-button", className)}
        size={size === "sm" ? "md" : "lg"}
        variant={variant === "default" || variant === "destructive" ? "filled" : "glass"}
        destructive={variant === "destructive"}
        type={type}
        {...props}
      />
    )
  }

  const Comp = asChild ? Slot.Root : "button"
  return (
    <Comp
      data-slot="button"
      data-variant={variant}
      data-admin-size={size}
      className={cn(buttonVariants({ variant, size, className }))}
      type={asChild ? type : type ?? "button"}
      {...props}
    />
  )
}

export { Button, buttonVariants }
