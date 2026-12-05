// SPDX-License-Identifier: GPL-2.0
/*
 * lapmode_fan - Independent dual-fan EC control for ThinkPad laptops
 *
 * Exposes /sys/kernel/lapmode_fan/{fan1,fan2,fan1_rpm,fan2_rpm} using
 * read-modify-write on EC register 0x31 bit 0 (fan select) + 0x2F (fan control),
 * always restoring 0x31 bit 0 to Fan 1 under a mutex so thinkpad_acpi stays happy.
 * On unload, both fans are restored to EC auto mode (0x80).
 */

#include <linux/acpi.h>
#include <linux/kernel.h>
#include <linux/kobject.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/string.h>
#include <linux/sysfs.h>

#define EC_REG_FAN_CTRL   0x2f
#define EC_REG_FAN_SELECT 0x31
#define EC_REG_FAN_RPM_LO 0x84
#define EC_REG_FAN_RPM_HI 0x85
#define EC_FAN_AUTO       0x80

static DEFINE_MUTEX(lapmode_fan_lock);
static struct kobject *lapmode_fan_kobj;

static int select_fan(int fan)
{
	u8 val;
	int rc = ec_read(EC_REG_FAN_SELECT, &val);

	if (rc < 0)
		return rc;

	if (fan == 2)
		val |= 0x01;
	else
		val &= 0xfe;

	return ec_write(EC_REG_FAN_SELECT, val);
}

static int read_fan_reg(int fan, u8 *out)
{
	int rc;

	mutex_lock(&lapmode_fan_lock);
	rc = select_fan(fan);
	if (!rc)
		rc = ec_read(EC_REG_FAN_CTRL, out);
	if (fan == 2)
		select_fan(1);
	mutex_unlock(&lapmode_fan_lock);

	return rc;
}

static int write_fan_reg(int fan, u8 val)
{
	int rc;

	mutex_lock(&lapmode_fan_lock);
	rc = select_fan(fan);
	if (!rc)
		rc = ec_write(EC_REG_FAN_CTRL, val);
	if (fan == 2)
		select_fan(1);
	mutex_unlock(&lapmode_fan_lock);

	return rc;
}

static int read_fan_rpm(int fan, unsigned int *rpm)
{
	u8 lo = 0, hi = 0;
	int rc;

	mutex_lock(&lapmode_fan_lock);
	rc = select_fan(fan);
	if (!rc)
		rc = ec_read(EC_REG_FAN_RPM_LO, &lo);
	if (!rc)
		rc = ec_read(EC_REG_FAN_RPM_HI, &hi);
	if (fan == 2)
		select_fan(1);
	mutex_unlock(&lapmode_fan_lock);

	if (!rc)
		*rpm = ((unsigned int)hi << 8) | lo;

	return rc;
}

static ssize_t format_level(char *buf, u8 raw)
{
	if (raw & EC_FAN_AUTO)
		return sysfs_emit(buf, "auto\n");
	return sysfs_emit(buf, "%u\n", (unsigned int)(raw & 0x07));
}

static int parse_level(const char *buf, u8 *out)
{
	char tmp[16];
	size_t len;

	len = strscpy(tmp, buf, sizeof(tmp));
	if (len == (size_t)-E2BIG)
		return -EINVAL;
	strim(tmp);

	if (sysfs_streq(tmp, "auto")) {
		*out = EC_FAN_AUTO;
		return 0;
	}
	if (strlen(tmp) == 1 && tmp[0] >= '0' && tmp[0] <= '7') {
		*out = (u8)(tmp[0] - '0');
		return 0;
	}
	return -EINVAL;
}

static ssize_t fan1_show(struct kobject *kobj, struct kobj_attribute *attr, char *buf)
{
	u8 val;
	int rc = read_fan_reg(1, &val);

	if (rc < 0)
		return rc;
	return format_level(buf, val);
}

static ssize_t fan1_store(struct kobject *kobj, struct kobj_attribute *attr,
			  const char *buf, size_t count)
{
	u8 val;
	int rc = parse_level(buf, &val);

	if (rc < 0)
		return rc;
	rc = write_fan_reg(1, val);
	return rc < 0 ? rc : count;
}

static ssize_t fan2_show(struct kobject *kobj, struct kobj_attribute *attr, char *buf)
{
	u8 val;
	int rc = read_fan_reg(2, &val);

	if (rc < 0)
		return rc;
	return format_level(buf, val);
}

static ssize_t fan2_store(struct kobject *kobj, struct kobj_attribute *attr,
			  const char *buf, size_t count)
{
	u8 val;
	int rc = parse_level(buf, &val);

	if (rc < 0)
		return rc;
	rc = write_fan_reg(2, val);
	return rc < 0 ? rc : count;
}

static ssize_t fan1_rpm_show(struct kobject *kobj, struct kobj_attribute *attr, char *buf)
{
	unsigned int rpm;
	int rc = read_fan_rpm(1, &rpm);

	if (rc < 0)
		return rc;
	return sysfs_emit(buf, "%u\n", rpm);
}

static ssize_t fan2_rpm_show(struct kobject *kobj, struct kobj_attribute *attr, char *buf)
{
	unsigned int rpm;
	int rc = read_fan_rpm(2, &rpm);

	if (rc < 0)
		return rc;
	return sysfs_emit(buf, "%u\n", rpm);
}

static struct kobj_attribute fan1_attr = __ATTR_RW(fan1);
static struct kobj_attribute fan2_attr = __ATTR_RW(fan2);
static struct kobj_attribute fan1_rpm_attr = __ATTR_RO(fan1_rpm);
static struct kobj_attribute fan2_rpm_attr = __ATTR_RO(fan2_rpm);

static struct attribute *lapmode_fan_attrs[] = {
	&fan1_attr.attr,
	&fan2_attr.attr,
	&fan1_rpm_attr.attr,
	&fan2_rpm_attr.attr,
	NULL,
};

static const struct attribute_group lapmode_fan_group = {
	.attrs = lapmode_fan_attrs,
};

static int __init lapmode_fan_init(void)
{
	int rc;

	lapmode_fan_kobj = kobject_create_and_add("lapmode_fan", kernel_kobj);
	if (!lapmode_fan_kobj)
		return -ENOMEM;

	rc = sysfs_create_group(lapmode_fan_kobj, &lapmode_fan_group);
	if (rc) {
		kobject_put(lapmode_fan_kobj);
		return rc;
	}

	pr_info("lapmode_fan: loaded (/sys/kernel/lapmode_fan)\n");
	return 0;
}

static void __exit lapmode_fan_exit(void)
{
	write_fan_reg(2, EC_FAN_AUTO);
	write_fan_reg(1, EC_FAN_AUTO);

	sysfs_remove_group(lapmode_fan_kobj, &lapmode_fan_group);
	kobject_put(lapmode_fan_kobj);
	pr_info("lapmode_fan: unloaded (restored both fans to auto)\n");
}

module_init(lapmode_fan_init);
module_exit(lapmode_fan_exit);

MODULE_LICENSE("GPL");
MODULE_DESCRIPTION("Independent dual-fan EC control for ThinkPad laptops");
